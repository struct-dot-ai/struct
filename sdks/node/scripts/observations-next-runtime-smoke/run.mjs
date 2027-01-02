#!/usr/bin/env node
// Next.js smoke check for the Observations runtime, with the packed SDK: a Next.js 16 app wired
// with `withStruct` and `struct.init()` in `instrumentation.ts` (handing over STRUCT_NEXT_FLUSH),
// built with webpack and with Turbopack, served by `next start` against a local stand-in for
// Struct's API and ingest that serves definitions compiled with the real SIL compiler. For each
// build, with Struct's private provider and with an app-owned provider, it checks that:
//
// - the capture core loads inside Next.js and the route's first-party function binds;
// - a call of `plan(21)` under a trace context returns `{ total: 42 }`, and the request keeps one
//   stable Vercel-style request context whose `waitUntil` stores its callbacks;
// - the minified text of guarded functions returns and throws the same in an empty context;
// - running the stored callbacks after the response, before any explicit flush or shutdown,
//   delivers the event (with its values and trace ID), the span (with its parent) and counter
//   and histogram points, read back with the codec;
// - after `struct.shutdown()` every slot is 0, no runtime owns the registry, and no
//   configuration request follows; the app-owned provider still exports.
//
// Needs: `npm --prefix sdks/node run build`, Node 24, npm registry access, and Rust (the
// codec and compiler run through the `node_fixtures` example). Run it on a Linux VM:
//   node sdks/node/scripts/observations-next-runtime-smoke/run.mjs
// Set SMOKE_SDK_ARCHIVE and SMOKE_NEXT_VERSION to use a specific archive and Next.js release.
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

import { runsElsewhere, startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-next-runtime-smoke-"));
const app = join(work, "app");
const SERVICE = "smoke-next";
const ENVIRONMENT = "smoke";
const PACKAGE = "smoke-next";
const TRACE = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT = "00f067aa0ba902b7";
const PORT = Number(process.env.SMOKE_PORT ?? 3124);
const log = (line) => console.log(line);

// --- Definitions, compiled for Node with the real compiler, and the stand-in API and ingest ---
const target = { module: `${PACKAGE}/lib/planner.ts`, symbol: "plan" };
const definitions = [
  {
    observation: "obs_next_event",
    definition: {
      target,
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" }, limit: { read: "args['limit']", type: "int" } },
      emit: { event: { name: "next.plan.result", severity: "info", attributes: { "next.total": { field: "total" }, "next.limit": { field: "limit" } } } },
    },
  },
  {
    observation: "obs_next_span",
    definition: {
      target,
      start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: "next.plan", kind: "internal", parent: "current", attributes: { "next.limit": { field: "limit" } } } },
      on: [
        {
          at: { event: "return" },
          capture: { took: { read: "duration_s", type: "float" } },
          emit: {
            metrics: [
              { type: "counter", name: "next.plan.calls", unit: "{call}", value: 1, attributes: {} },
              { type: "histogram", name: "next.plan.duration", unit: "s", value: { field: "took" }, attributes: {} },
            ],
          },
        },
      ],
    },
  },
];
const { api, requests, batches, decode, close } = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT });

// --- The app, with the packed SDK -------------------------------------------------------------
const tarball = process.env.SMOKE_SDK_ARCHIVE ?? join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
const write = (file, text) => {
  mkdirSync(dirname(join(app, file)), { recursive: true });
  writeFileSync(join(app, file), text);
};
write(
  "package.json",
  JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, scripts: {} }, null, 2)
);
write("tsconfig.json", JSON.stringify({ compilerOptions: { strict: true, module: "esnext", moduleResolution: "bundler", jsx: "preserve", target: "es2022", skipLibCheck: true, noEmit: true, incremental: false, isolatedModules: true, esModuleInterop: true, allowJs: true, lib: ["dom", "es2022"], plugins: [{ name: "next" }] }, include: ["**/*.ts", "**/*.tsx"], exclude: ["node_modules"] }, null, 2));
write("next.config.mjs", `import { withStruct } from "@struct-ai/sdk/next";\nexport default withStruct({});\n`);
write(
  "instrumentation.ts",
  `export async function register() {
  if (process.env.NEXT_RUNTIME !== "nodejs") return;
  const { context } = await import("@opentelemetry/api");
  const { AsyncLocalStorageContextManager } = await import("@opentelemetry/context-async-hooks");
  context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
  // Vercel's request context, as @vercel/otel reads it: the route sets one per request.
  (globalThis as any)[Symbol.for("@vercel/request-context")] = { get: () => (globalThis as any).__smokeRequest };
  const { struct } = await import("@struct-ai/sdk");
  const { enableRequestFlush } = await import("@struct-ai/sdk/next");
  enableRequestFlush(process.env.STRUCT_NEXT_FLUSH);
  // The routes use this same instance: the bundle may load the SDK's other (CommonJS) copy.
  (globalThis as any).__smokeStruct = struct;
  let provider, exporter;
  if (process.env.SMOKE_PROVIDER === "app") {
    const { InMemorySpanExporter, NodeTracerProvider, SimpleSpanProcessor } = await import("@opentelemetry/sdk-trace-node");
    const { resourceFromAttributes } = await import("@opentelemetry/resources");
    exporter = new InMemorySpanExporter();
    provider = new NodeTracerProvider({ resource: resourceFromAttributes({ "service.name": "smoke-app-provider" }),
      spanProcessors: [new SimpleSpanProcessor(exporter)] });
  }
  (globalThis as any).__smokeProvider = { provider, exporter };
  struct.init({ ingestKey: "sk-smoke", endpoint: ${JSON.stringify(api)}, apiUrl: ${JSON.stringify(api)}, serviceName: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)}, ...(provider === undefined ? {} : { tracerProvider: provider }) });
  await struct.ready;
  const probe = struct.getTracer("smoke").startSpan("smoke.provider.probe") as any;
  (globalThis as any).__smokeOrdinaryResource = probe.resource.attributes["service.name"];
  if (provider !== undefined) probe.end();
}
`
);
write("lib/planner.ts", `export function plan(limit: number): { total: number } {\n  return { total: limit * 2 };\n}\nexport function fail(n: number): never {\n  throw new Error("no plan for " + n);\n}\nexport const half = (n: number): number => n / 2;\n`);
write("app/layout.tsx", `export default function Layout({ children }: { children: React.ReactNode }) {\n  return <html><body>{children}</body></html>;\n}\n`);
write("app/page.tsx", `export default function Page() {\n  return <p>smoke</p>;\n}\n`);
const route = (body) => `import { context, trace, TraceFlags } from "@opentelemetry/api";\nimport { fail, half, plan } from "../../../lib/planner";\nexport const dynamic = "force-dynamic";\nexport async function GET() {\n${body}\n}\n`;
write(
  "app/api/state/route.ts",
  route(`  // Uses plan, so this route loads the planner module too (and its guards register).
  const registry = (globalThis as any)[Symbol.for("struct.observations.runtime/1")];
  const modules = registry?.owner?.modules ?? [];
  return Response.json({ owner: registry?.owner !== undefined, bound: modules.some((m: any) => m.slots.some(Boolean)), planLoaded: typeof plan === "function",
    texts: [plan, half, fail].map(String), ordinaryResource: (globalThis as any).__smokeOrdinaryResource });`)
);
write(
  "app/api/plan/route.ts",
  route(`  // One stable request context for this request; its waitUntil keeps callbacks for later.
  const tasks: unknown[] = [];
  (globalThis as any).__smokeRequest = { waitUntil: (task: unknown) => tasks.push(task) };
  (globalThis as any).__smokeTasks = tasks;
  const span = trace.setSpanContext(context.active(), { traceId: ${JSON.stringify(TRACE)}, spanId: ${JSON.stringify(PARENT)}, traceFlags: TraceFlags.SAMPLED });
  const result = context.with(span, () => plan(21));
  return Response.json({ result, scheduled: tasks.length });`)
);
write(
  "app/api/after/route.ts",
  route(`  // The response was sent: run what waitUntil kept, as Vercel does.
  const tasks = ((globalThis as any).__smokeTasks ?? []) as unknown[];
  (globalThis as any).__smokeRequest = undefined;
  await Promise.all(tasks.map((task) => (typeof task === "function" ? (task as () => unknown)() : task)));
  return Response.json({ ran: tasks.length, at: Date.now() });`)
);
write(
  "app/api/shutdown/route.ts",
  route(`  const registry = (globalThis as any)[Symbol.for("struct.observations.runtime/1")];
  const modules = [...(registry?.owner?.modules ?? [])];
  await (globalThis as any).__smokeStruct.shutdown(2000);
  const { provider, exporter } = (globalThis as any).__smokeProvider;
  let appSpans = null;
  if (provider !== undefined) {
    provider.getTracer("smoke-app").startSpan("smoke.app.after").end();
    await provider.forceFlush();
    appSpans = exporter.getFinishedSpans().map((span: any) => span.name);
    await provider.shutdown();
  }
  return Response.json({ modules: modules.length, slots: modules.flatMap((m: any) => m.slots), owner: registry?.owner !== undefined, appSpans, at: Date.now() });`)
);
log(`app: ${app}`);
log(`SDK archive sha256: ${createHash("sha256").update(readFileSync(tarball)).digest("hex")}`);
execFileSync(
  "npm",
  ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, `next@${process.env.SMOKE_NEXT_VERSION ?? "16"}`, "react@19", "react-dom@19", "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2", "@opentelemetry/sdk-trace-node@2", "@opentelemetry/resources@2", "typescript@5", "@types/react@19", "@types/node@24"],
  { cwd: app, stdio: "inherit" }
);
log(`node ${process.version}, next ${JSON.parse(readFileSync(join(app, "node_modules", "next", "package.json"), "utf8")).version}`);

const get = async (path) => {
  const response = await fetch(`http://127.0.0.1:${PORT}${path}`);
  return { status: response.status, body: await response.json() };
};

let failed = false;
for (const bundler of ["webpack", "turbopack"]) {
  log(`=== ${bundler}`);
  requests.length = 0;
  batches.length = 0;
  execFileSync("npx", ["next", "build", bundler === "webpack" ? "--webpack" : "--turbopack"], {
    cwd: app,
    stdio: ["ignore", "ignore", "inherit"],
    env: { ...process.env, NEXT_TELEMETRY_DISABLED: "1" },
  });
  // Next.js minifies the marker comment away; the header's registry key stays in the output.
  let guardedChunk = "";
  try {
    guardedChunk = execFileSync("grep", ["-rl", "--include=*.js", "struct.observations.runtime/1", join(app, ".next", "server")], { encoding: "utf8" }).trim();
  } catch {
    guardedChunk = "";
  }
  for (const provider of ["private", "app"]) {
    requests.length = 0;
    batches.length = 0;
    const child = spawn("npx", ["next", "start", "--hostname", "127.0.0.1", "-p", String(PORT)], {
      cwd: app,
      detached: true,
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, NEXT_TELEMETRY_DISABLED: "1", SMOKE_PROVIDER: provider },
    });
    let output = "";
    const closed = new Promise((resolve) => child.once("close", () => resolve(true)));
    child.on("error", (error) => (output += error.message));
    child.stdout.on("data", (chunk) => (output += chunk));
    child.stderr.on("data", (chunk) => (output += chunk));
    try {
      let state;
      for (let i = 0; i < 100; i++) {
        await new Promise((resolve) => setTimeout(resolve, 200));
        try {
          state = (await get("/api/state")).body;
          if (state.bound) break;
        } catch {
          // Not listening yet.
        }
      }
      const plan = (await get("/api/plan")).body;
      const beforeWait = batches.length;
      const after = (await get("/api/after")).body;
      // Decode what arrived by now: before any explicit flush or shutdown.
      const early = { events: [], spans: [], metrics: [] };
      batches.forEach((batch, index) => {
        if (batch.at > after.at) return;
        const result = decode(batch.body, `${bundler}-${provider}-${index}`);
        for (const key of Object.keys(early)) early[key].push(...(result[key] ?? []));
      });
      const shutdown = (await get("/api/shutdown")).body;
      const pollsBefore = requests.filter((r) => r.path === "/api/observations/runtime/config").length;
      await new Promise((resolve) => setTimeout(resolve, 3000));
      const pollsAfter = requests.filter((r) => r.path === "/api/observations/runtime/config").length;
      const capabilities = requests.find((r) => r.path === "/api/observations/runtime/config")?.headers["x-struct-capabilities"] ?? "";
      log(`${bundler}/${provider} state: ${JSON.stringify(state)}; plan: ${JSON.stringify(plan)}; after: ${JSON.stringify(after)}; compact batches before waitUntil: ${beforeWait}`);
      log(`delivered before any explicit flush or shutdown: ${JSON.stringify({ events: early.events.map((e) => [e.event, e.trace_id, e.span_id, e.fields]), spans: early.spans.map((s) => [s.trace_id, s.span_id, s.parent_span_id]), metrics: early.metrics.map((m) => [m.metric, m.value]) })}`);
      log(`shutdown: ${JSON.stringify(shutdown)}; polls after shutdown: ${pollsAfter - pollsBefore}`);
      const checks = {
        "guards compiled into the server output": guardedChunk.length > 0,
        "native core advertised": capabilities.includes("native:node-js"),
        "the route's function bound (a nonzero slot)": state?.bound === true,
        "ordinary spans use the selected provider": state?.ordinaryResource === (provider === "app" ? "smoke-app-provider" : SERVICE),
        "plan(21) returns 42": plan.result?.total === 42,
        "guarded functions' minified text works elsewhere": runsElsewhere(state?.texts ?? [], [{ total: 42 }, 10.5, "Error: no plan for 21"]),
        "one flush scheduled on the request context": plan.scheduled === 1 && after.ran === 1,
        "exact event with values and the parent's IDs": early.events.length === 1 && early.events.some((e) => e.event === "next.plan.result" && e.fields["next.total"]?.int === "42" && e.fields["next.limit"]?.int === "21" && e.trace_id === TRACE && e.span_id === PARENT),
        "exact span under the request's trace": early.spans.length === 1 && early.spans.some((s) => s.trace_id === TRACE && s.parent_span_id === PARENT && /^[0-9a-f]{16}$/.test(s.span_id) && s.span_id !== PARENT),
        "one count and one positive duration": early.metrics.length === 2 && early.metrics.some((m) => m.metric === "next.plan.calls" && m.value.sum === "1") &&
          early.metrics.some((m) => m.metric === "next.plan.duration" && m.value.count === 1 && m.value.sum > 0),
        "slots dormant after shutdown": shutdown.modules > 0 && shutdown.slots.length > 0 && shutdown.slots.every((slot) => slot === 0),
        "no owner after shutdown": shutdown.owner === false,
        "no polls after shutdown": pollsAfter === pollsBefore,
        "the app's provider still exports after Struct shutdown": provider === "private" ? shutdown.appSpans === null :
          JSON.stringify(shutdown.appSpans) === JSON.stringify(["smoke.provider.probe", "smoke.app.after"]),
      };
      for (const [name, ok] of Object.entries(checks)) {
        log(`${ok ? "PASS" : "FAIL"} ${bundler}/${provider}: ${name}`);
        if (!ok) failed = true;
      }
    } catch (error) {
      failed = true;
      log(`FAIL ${bundler}/${provider}: ${error instanceof Error ? error.message : String(error)}`);
      log(output.slice(-2000));
    } finally {
      const signalGroup = (signal) => {
        if (child.pid === undefined) return;
        try {
          process.kill(-child.pid, signal);
        } catch (error) {
          if (error.code !== "ESRCH") throw error;
        }
      };
      signalGroup("SIGTERM");
      if (!(await Promise.race([closed, delay(3_000, false, { ref: false })]))) {
        signalGroup("SIGKILL");
        await closed;
      }
    }
  }
}
close();
process.exit(failed ? 1 : 0);
