#!/usr/bin/env node
// Installed-package checks for event-only captures whose text is typed after the call. Packs
// @struct-ai/sdk, installs the tarball with @opentelemetry/api in a throwaway Node service, and runs
// each check as a child process (load-time entry, `--unhandled-rejections=throw`) against a local
// stand-in for Struct's API and ingest; every batch is decoded with the codec. Each check runs
// twice: once as shipped ("deferred"), and once with the core's pending hook removed so every
// capture is typed and queued in the call ("in-call"). Decoded fields, order, trace context and
// refusal counts must match between the two. Checks, selectable with DEFERRED_CHECKS
// (comma-separated, default all):
//
// - `settle`: plain text through an enter-only guard, a result-only (terminal) guard and a
//   function with both: each call leaves work pending, none is left after one microtask, and no
//   flush runs.
// - `bounds`: 1,025 events in one task (the 1,025th settles all 1,024 waiting and is queued in the
//   call), 256 texts of 4,096 units (1,048,576 units) and a 257th, and one text over 4,096 units
//   (typed in the call); then a queue filled past its byte limit, drained, and captured into again.
// - `alternate`: 100,000 captures in one task, alternating a plain event and a gated one (typed
//   in the call): at most one settlement callback is ever outstanding.
// - `sliced`: a 64-unit slice of a 32 MiB string is captured and the app drops both. The parent
//   stays reachable while the event waits and is released after settlement.
// - `shutdown`: shutdown starts in the same task as a capture; the event is delivered.
// - `faults`: ten settlements throw; capture turns off with `repeated_faults`, and every call
//   returns its normal result.
// - `tracectx`: consecutive events under two valid span contexts (flags 1 and 0) in one task, then
//   one with no context, before settlement: each event keeps its own capture-time context.
// - `revision`: an overlay's Observation at publication revision 10, with revision 11 staged. In
//   one task: a capture, the publication of 11, and a second capture. The first event carries
//   revision 10 and the second 11, both with the overlay owner; the staged plan can't be
//   published twice.
//
// Every check also counts getters and coercions on an extra argument no definition reads: all
// stay zero.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.22.3+, 24.13.1+ or 26, npm registry access,
// and Rust (the codec and compiler run through the `node_fixtures` example).
//   node sdks/node/scripts/observations-packed-deferred/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { configPackage, startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-packed-deferred-"));
const app = join(work, "app");
const SERVICE = "deferred-svc";
const ENVIRONMENT = "deferred";
const PACKAGE = "@acme/deferred";
const ALL = ["settle", "bounds", "alternate", "sliced", "shutdown", "faults", "tracectx", "revision"];
const ONLY = (process.env.DEFERRED_CHECKS ?? ALL.join(",")).split(",").map((name) => name.trim());
const log = (line) => console.log(line);

const target = (symbol) => ({ module: `${PACKAGE}/src/notes.mjs`, symbol });
const text = (name, path) => ({ [name]: { read: path, type: "string" } });
const event = (name, field) => ({ event: { name, severity: "info", attributes: { [field]: { field } } } });
const definitions = [
  { observation: "obs_note", definition: { target: target("note"), at: { event: "enter" }, capture: text("text", "args['text']"), emit: event("deferred.note", "text") } },
  { observation: "obs_label", definition: { target: target("label"), at: { event: "return" }, capture: text("label", "result"), emit: event("deferred.label", "label") } },
  { observation: "obs_tag_enter", definition: { target: target("tag"), at: { event: "enter" }, capture: text("text", "args['text']"), emit: event("deferred.tag.enter", "text") } },
  { observation: "obs_tag_return", definition: { target: target("tag"), at: { event: "return" }, capture: text("tag", "result"), emit: event("deferred.tag.return", "tag") } },
  {
    observation: "obs_gate",
    definition: {
      target: target("gate"),
      at: { event: "enter" },
      capture: text("text", "args['text']"),
      when: { present: { path: "args['text']" } },
      emit: event("deferred.gate", "text"),
    },
  },
  { observation: "obs_later", definition: { target: target("later"), at: { event: "enter" }, capture: text("value", "args['value']"), emit: event("deferred.later", "value") } },
];
const OVERLAY = { kind: "overlay", overlayId: "extra" };
const overlayRow = { kind: "overlay", overlayId: "extra", revision: 3, expiryGeneration: 2, expiresAt: new Date(Date.now() + 3_600_000).toISOString() };
const packageRows = { owners: { obs_later: OVERLAY }, rows: [overlayRow] };
const standIn = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT, revision: 10, ...packageRows });
const { api } = standIn;

// Revision 11: the same records and owners, staged by the `revision` check before its capture.
const next = configPackage(standIn.records, packageRows);
writeFileSync(join(work, "revision-11.json"), JSON.stringify({ revision: 11, artifactId: "art_11", payload: next.payload.toString("base64"), decodedBytes: next.decodedBytes, sha: next.sha }));

const packed = JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], { cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20 }))[0];
const tarball = join(work, packed.filename);
const digest = createHash("sha256").update(readFileSync(tarball)).digest("hex");
let commit = "unknown";
try {
  commit = execFileSync("git", ["rev-parse", "HEAD"], { cwd: sdk, encoding: "utf8" }).trim();
} catch {
  // Not a checkout.
}
mkdirSync(join(app, "src"), { recursive: true });
writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, type: "module" }));
writeFileSync(
  join(app, "src", "notes.mjs"),
  `export function note(text, extra) {
  return text.length;
}
export function label(text, extra) {
  return text;
}
export function tag(text, extra) {
  return text + "!";
}
export function gate(text, extra) {
  return text.length;
}
export function later(value, extra) {
  return value.length;
}
`
);
execFileSync("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"], { cwd: app, stdio: "inherit" });
log(`package ${packed.filename}, sha256 ${digest}, built from ${commit}`);

writeFileSync(
  join(app, "check.mjs"),
  `
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { context, trace } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { StructSDK } from "@struct-ai/sdk";
import { gate, label, later, note, tag } from "./src/notes.mjs";

const CHECK = process.env.CHECK;
const DEFERRED = process.env.DEFERRED === "1";
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
const touched = { getter: 0, coercion: 0 };
// An argument no definition reads: a getter or coercion the SDK ran on it counts.
const extra = {
  get value() { touched.getter++; return 1; },
  toString() { touched.coercion++; return "x"; },
  valueOf() { touched.coercion++; return 1; },
  [Symbol.toPrimitive]() { touched.coercion++; return 1; },
};
const sdk = new StructSDK();
sdk.init({ ingestKey: "sk-deferred", endpoint: process.env.API, apiUrl: process.env.API, serviceName: "${SERVICE}", environment: "${ENVIRONMENT}" });
const runtime = sdk._observations;
await runtime.ready;
for (let i = 0; i < 250 && !runtime.capturingNow; i++) await new Promise((resolve) => setTimeout(resolve, 20));
assert.equal(runtime.capturingNow, true, "configuration bound");
const core = runtime.core;
// The in-call run: with no pending hook, every capture is typed and queued in the call.
if (!DEFERRED) core.onPending = undefined;
// Settlement callbacks the runtime asked for that have not run yet.
let requested = 0;
let outstanding = 0;
let most = 0;
if (DEFERRED) {
  const ask = core.onPending;
  core.onPending = () => {
    requested++;
    most = Math.max(most, ++outstanding);
    ask();
  };
  const settle = core.settleScheduled.bind(core);
  core.settleScheduled = () => {
    outstanding--;
    settle();
  };
}
let flushes = 0;
const drain = core.drain.bind(core);
core.drain = () => {
  flushes++;
  return drain();
};
const tick = () => new Promise((resolve) => queueMicrotask(resolve));
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
// Flushes until the core's queue is empty: one flush sends at most 32 batches of 512 records.
const emptyQueue = async () => {
  for (let i = 0; i < 100 && core.queueTail !== core.queueHead; i++) await runtime.forceFlush();
};
const out = { check: CHECK, deferred: DEFERRED };

if (CHECK === "settle") {
  const pending = [];
  const results = [];
  for (const [fn, input] of [[note, "plain note"], [label, "plain label"], [tag, "plain tag"]]) {
    const before = flushes;
    results.push(fn(input, extra));
    pending.push(core.pending);
    await tick();
    pending.push(core.pending, flushes - before);
  }
  out.pending = pending;
  out.results = results;
} else if (CHECK === "bounds") {
  const marks = [];
  for (let i = 0; i < 1025; i++) {
    note("e" + i, extra);
    if (i >= 1023) marks.push(core.pending);
  }
  await tick();
  const wide = "w".repeat(4092);
  for (let i = 0; i < 257; i++) {
    note(wide + String(i).padStart(4, "0"), extra);
    if (i >= 255) marks.push(core.pending);
  }
  await tick();
  note("o".repeat(4097), extra);
  marks.push(core.pending);
  await tick();
  await emptyQueue();
  const before = core.refusedCounts.queue_full ?? 0;
  // Past the queue's 4 MiB: about 4 KiB events in one task, until some are refused.
  const big = "q".repeat(4000);
  for (let i = 0; i < 1200; i++) note(big + String(i).padStart(4, "0"), extra);
  marks.push(core.pending);
  await tick();
  out.queueFull = (core.refusedCounts.queue_full ?? 0) - before;
  await emptyQueue();
  note("after drain", extra);
  await tick();
  await emptyQueue();
  out.marks = marks;
} else if (CHECK === "alternate") {
  let sum = 0;
  for (let i = 0; i < 50_000; i++) {
    sum += note("p" + (i % 10), extra);
    sum += gate("g" + (i % 10), extra);
  }
  await tick();
  out.pendingSettled = core.pending;
  out.sum = sum;
  await emptyQueue();
} else if (CHECK === "sliced") {
  const heap = () => {
    globalThis.gc();
    const { heapUsed, external } = process.memoryUsage();
    return heapUsed + external;
  };
  const base = heap();
  // A flat 32 MiB string: a slice of it keeps all of it reachable.
  let parent = "a".repeat(32 << 20) + "b";
  let slice = parent.slice(1, 65);
  const withParent = heap() - base;
  note(slice, extra);
  parent = null;
  slice = null;
  out.pending = core.pending;
  const whilePending = heap() - base;
  await tick();
  const afterSettle = heap() - base;
  out.mib = [withParent, whilePending, afterSettle].map((bytes) => Math.round(bytes / 1048576));
} else if (CHECK === "shutdown") {
  note("pending at shutdown", extra);
  out.pending = core.pending;
  const done = sdk.shutdown(3000);
  out.pendingAfterStart = core.pending;
  await done;
} else if (CHECK === "faults") {
  const results = [];
  let faults = 0;
  if (DEFERRED) {
    const emit = core.emitRule.bind(core);
    core.emitRule = (item) => {
      if (faults < 10) {
        faults++;
        throw new Error("settlement failed");
      }
      return emit(item);
    };
  }
  for (let i = 0; i < 12; i++) {
    results.push(note("fault " + i, extra));
    await tick();
  }
  out.faults = faults;
  out.results = results;
  out.capturing = runtime.capturingNow;
  out.code = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.health?.conditions?.get("process:core")?.code ?? null;
} else if (CHECK === "tracectx") {
  const spans = [
    { traceId: "0af7651916cd43dd8448eb211c80319c", spanId: "b7ad6b7169203331", traceFlags: 1 },
    { traceId: "4bf92f3577b34da6a3ce929d0e0e4736", spanId: "00f067aa0ba902b7", traceFlags: 0 },
  ];
  const pending = [];
  for (let i = 0; i < 2; i++) {
    context.with(trace.setSpanContext(context.active(), spans[i]), () => note("ctx " + i, extra));
    pending.push(core.pending);
  }
  note("ctx none", extra);
  out.activeAfter = trace.getSpanContext(context.active()) ?? null;
  pending.push(core.pending);
  await tick();
  pending.push(core.pending);
  out.pending = pending;
} else if (CHECK === "revision") {
  // Revision 11 goes through the runtime's own publication path. The first capture runs in the
  // same task immediately before publication (as the runtime enters the core to publish), so it
  // is still waiting when revision 11 is published; the second runs once the new guards are
  // written.
  const staged = JSON.parse(readFileSync(process.env.REVISION_FILE, "utf8"));
  const payload = Buffer.from(staged.payload, "base64");
  const descriptor = Buffer.from(JSON.stringify({
    format: "struct-config/1",
    kind: "full",
    scope: { tenantId: "t_smoke", service: "${SERVICE}", environment: "${ENVIRONMENT}", incarnation: "inc_1" },
    result: { revision: staged.revision, artifactId: staged.artifactId },
    head: { revision: staged.revision },
    compressedBytes: payload.length,
    decodedBytes: staged.decodedBytes,
    payloadSha256: staged.sha,
    serverNow: new Date().toISOString(),
  }));
  const pending = {};
  const publish = core.publishPrepared.bind(core);
  let plan;
  // Records revision 11's publication only: shutdown publishes again later.
  core.publishPrepared = (prepared) => {
    if (plan !== undefined) return publish(prepared);
    plan = prepared;
    pending.atPublication = core.pending;
    const published = publish(prepared);
    pending.afterPublication = core.pending;
    out.published = published;
    return published;
  };
  let armed = false;
  let inside = false;
  let inCore = runtime.inCore;
  Object.defineProperty(runtime, "inCore", {
    configurable: true,
    get: () => inCore,
    set: (value) => {
      if (value === true && armed && !inside) {
        armed = false;
        inside = true;
        try {
          later("before", extra);
          pending.beforeCapture = core.pending;
        } finally {
          inside = false;
        }
      }
      inCore = value;
    },
  });
  const slots = runtime.prepareSlots;
  runtime.prepareSlots = function* (prepared) {
    const result = yield* slots.call(this, prepared);
    // The runtime's next entry into the core is the publication.
    armed = true;
    return result;
  };
  // As the configuration client samples it when it sends the request: the overlay's expiry is
  // measured from it.
  const requestStarted = { wall: Date.now(), mono: Number(process.hrtime.bigint()) / 1e6 };
  const refusal = await runtime.applyPackage({ descriptor, payload, requestStarted });
  delete runtime.inCore;
  runtime.inCore = inCore;
  out.revisionAfter = core.ready?.revision;
  later("after", extra);
  pending.afterCapture = core.pending;
  await tick();
  pending.settled = core.pending;
  out.refusal = refusal;
  out.republished = plan === undefined ? null : publish(plan);
  out.pending = pending;
  await emptyQueue();
}
out.refused = { ...core.refusedCounts };
if (DEFERRED) Object.assign(out, { requested, most, outstanding });
out.touched = touched;
out.retained = runtime.retained();
if (CHECK !== "shutdown") await sdk.shutdown(3000);
console.log("RESULT " + JSON.stringify(out));
`
);

/** Runs one check in a child; resolves its status, RESULT line, decoded events and refusal reasons. */
async function run(name, deferred) {
  const fromBatch = standIn.batches.length;
  const args = ["--unhandled-rejections=throw", "--expose-gc", "--import", "@struct-ai/sdk/observations", "check.mjs"];
  const env = { ...process.env, API: api, CHECK: name, DEFERRED: deferred ? "1" : "0", REVISION_FILE: join(work, "revision-11.json") };
  const out = await new Promise((resolve) => {
    const child = spawn(process.execPath, args, { cwd: app, env });
    let stdout = "";
    let stderr = "";
    const timer = setTimeout(() => child.kill("SIGKILL"), 180_000);
    child.stdout.on("data", (chunk) => (stdout += chunk));
    child.stderr.on("data", (chunk) => (stderr += chunk));
    child.on("close", (status) => {
      clearTimeout(timer);
      resolve({ status, stdout, stderr });
    });
  });
  // Batches sent during shutdown arrive just after the child exits.
  await new Promise((resolve) => setTimeout(resolve, 300));
  const result = JSON.parse(/^RESULT (.*)$/m.exec(out.stdout)?.[1] ?? "null");
  // Batches can arrive out of order: order them by their sequence in the stream.
  const decoded = standIn.batches
    .slice(fromBatch)
    .map((batch, i) => standIn.decode(batch.body, `${name}-${deferred}-${i}`))
    .sort((a, b) => (BigInt(a.sequence) < BigInt(b.sequence) ? -1 : BigInt(a.sequence) > BigInt(b.sequence) ? 1 : 0));
  const events = decoded.flatMap((batch) => batch.events ?? []).filter((e) => e.event.startsWith("deferred."));
  const reasons = {};
  for (const batch of decoded) for (const [reason, count] of Object.entries(batch.reasons ?? {})) reasons[reason] = (reasons[reason] ?? 0) + count;
  const label = `${name} ${deferred ? "deferred" : "in-call"}`;
  log(`${label}: exit ${out.status}, ${decoded.length} batches, ${events.length} events, refusals at ingest ${JSON.stringify(reasons)}; result ${JSON.stringify(result)}`);
  if (out.status !== 0) log(`${label} stderr: ${out.stderr.slice(-2000)}`);
  return { status: out.status, result, events, reasons };
}

const shape = (events) => events.map((e) => [e.event, e.observation, e.overlay, e.publication_revision, e.trace_id, e.span_id, e.flags, JSON.stringify(e.fields)]);
const checks = {};
const check = (name, ok) => (checks[name] = Boolean(ok));
const value = (e) => Object.values(e.fields)[0]?.string;

for (const name of ONLY) {
  const reference = await run(name, false);
  const deferred = await run(name, true);
  const r = deferred.result;
  check(`${name}: both runs exit 0`, reference.status === 0 && deferred.status === 0 && r !== null && reference.result !== null);
  check(`${name}: no getter or coercion ran, nothing is held, no settlement callback left outstanding`, JSON.stringify(r?.touched) === JSON.stringify({ getter: 0, coercion: 0 }) && r?.retained?.invocations === 0 && r?.retained?.frames === 0 && r?.outstanding === 0);
  // With faults injected, the deferred run stops capturing and the in-call run doesn't.
  if (name !== "faults") {
    check(`${name}: decoded events, fields, order, owners, revisions and trace context match the in-call run`, JSON.stringify(shape(reference.events)) === JSON.stringify(shape(deferred.events)));
    check(`${name}: refusal counts in the core and at ingest match the in-call run`, JSON.stringify(reference.result?.refused) === JSON.stringify(r?.refused) && JSON.stringify(reference.reasons) === JSON.stringify(deferred.reasons));
  }
  const values = deferred.events.map(value);
  if (name === "settle") {
    check("settle: each call leaves work pending, none after one microtask, and no flush runs", JSON.stringify(r?.pending) === JSON.stringify([1, 0, 0, 1, 0, 0, 2, 0, 0]));
    check("settle: results unchanged, all four events arrive in order", JSON.stringify(r?.results) === JSON.stringify([10, "plain label", "plain tag!"]) && JSON.stringify(deferred.events.map((e) => e.event)) === JSON.stringify(["deferred.note", "deferred.label", "deferred.tag.enter", "deferred.tag.return"]));
  } else if (name === "bounds") {
    check("bounds: 1,024 events wait and the 1,025th settles them; 256 texts of 4,096 wait and the 257th settles them; text over 4,096 is typed in the call", JSON.stringify(r?.marks?.slice(0, 5)) === JSON.stringify([1024, 0, 256, 0, 0]));
    check("bounds: the full queue refused events, and capture resumed after the drain", r?.queueFull > 0 && values.at(-1) === "after drain");
    check("bounds: every event not refused arrives, in order", r !== null && deferred.events.length === 1025 + 257 + 1 + 1200 - r.queueFull + 1);
  } else if (name === "alternate") {
    log(`  alternate: ${r?.requested} settlement callbacks requested, at most ${r?.most} outstanding`);
    check("alternate: 50,000 plain and 50,000 gated captures, at most one settlement callback outstanding", r?.most === 1 && r?.sum === 200_000 && r?.pendingSettled === 0 && deferred.events.length === 100_000);
  } else if (name === "sliced") {
    log(`  sliced: heap above the start with the parent, while the slice waits, after settlement (MiB): deferred ${JSON.stringify(r?.mib)}, in-call ${JSON.stringify(reference.result?.mib)}`);
    check("sliced: the 32 MiB parent stays reachable while its slice waits and is released after settlement", r?.pending === 1 && r.mib[0] >= 30 && r.mib[1] >= 30 && r.mib[2] < 4);
    check("sliced: the slice arrives", JSON.stringify(values) === JSON.stringify(["a".repeat(64)]));
  } else if (name === "shutdown") {
    check("shutdown: the event pending when shutdown starts is delivered", r?.pending === 1 && r?.pendingAfterStart === 0 && JSON.stringify(values) === JSON.stringify(["pending at shutdown"]));
  } else if (name === "faults") {
    check("faults: ten settlement faults turn capture off with repeated_faults; calls return normally", r?.faults === 10 && r?.capturing === false && r?.code === "repeated_faults" && JSON.stringify(r?.results) === JSON.stringify(Array.from({ length: 12 }, (_, i) => `fault ${i}`.length)));
    check("faults: no faulted event arrives; the in-call run captures all twelve", deferred.events.length === 0 && reference.events.length === 12);
  } else if (name === "tracectx") {
    const got = deferred.events.map((e) => [e.trace_id, e.span_id, e.flags, value(e)]);
    check("tracectx: each event keeps its own capture-time context", JSON.stringify(got) === JSON.stringify([
      ["0af7651916cd43dd8448eb211c80319c", "b7ad6b7169203331", 1, "ctx 0"],
      ["4bf92f3577b34da6a3ce929d0e0e4736", "00f067aa0ba902b7", 0, "ctx 1"],
      [null, null, null, "ctx none"],
    ]) && r?.activeAfter === null && JSON.stringify(r?.pending) === JSON.stringify([1, 2, 3, 0]));
  } else if (name === "revision") {
    const got = deferred.events.map((e) => [e.observation, e.overlay, e.publication_revision, value(e)]);
    log(`  revision: ${JSON.stringify(got)}`);
    check("revision: the first event carries revision 10 and the second 11, both with the overlay owner", JSON.stringify(got) === JSON.stringify([["obs_later", "extra", 10, "before"], ["obs_later", "extra", 11, "after"]]));
    check("revision: the first event was still waiting at publication, which settled it first; the staged plan can't be published twice", r?.refusal === null && r?.published === true && r?.republished === false && JSON.stringify(r?.pending) === JSON.stringify({ beforeCapture: 1, atPublication: 1, afterPublication: 0, afterCapture: 1, settled: 0 }));
  }
  for (const e of deferred.events.slice(0, 3)) log(`  ${name} decoded: ${JSON.stringify({ ...e, fields: Object.fromEntries(Object.entries(e.fields).map(([k, v]) => [k, v.string?.length > 80 ? `${v.string.slice(0, 16)}… (${v.string.length} units)` : v])) })}`);
}

standIn.close();
log(`node ${process.version}, package ${packed.filename} sha256 ${digest}, built from ${commit}`);
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
const passed = Object.values(checks).length > 0 && Object.values(checks).every(Boolean);
if (passed) rmSync(work, { recursive: true, force: true });
else log(`kept ${work}`);
process.exit(passed ? 0 : 1);
