/**
 * dd-trace's own requests under Struct's plain Node preload: with dd-trace
 * 6.25.0, 6.26.0 or 6.27.0 loaded before or after the preload, dd-trace's uploads to its agent
 * (`PUT /v0.4/traces`) and its telemetry posts reach the agent, Struct records no span for any of
 * them, and Struct records the app's own requests exactly as it does without dd-trace. dd-trace sends
 * its own requests inside its internal no-op store; `src/untraced.ts:insideDdTraceNoop` reads it.
 * Everything runs on local ports; nothing leaves the machine.
 */
import { spawn } from "node:child_process";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { createServer, get as httpGet, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { nodeAtLeast } from "../helpers/otel-host.js";
import { decodeTraces, itemsOf, type DecodedSpan } from "../helpers/otlp-sink.js";

const packageDir = fileURLToPath(new URL("../..", import.meta.url));
const app = fileURLToPath(new URL("../helpers/dd-trace-app.cjs", import.meta.url));
const noopApp = fileURLToPath(new URL("../helpers/dd-trace-noop-app.cjs", import.meta.url));
const [major, minor, patch] = process.versions.node.split(".").map(Number) as [number, number, number];
const registerSupported =
  major >= 26 ||
  (major === 25 && minor >= 1) ||
  (major === 24 && (minor > 11 || (minor === 11 && patch >= 1))) ||
  (major === 22 && (minor > 22 || (minor === 22 && patch >= 3)));

/** Each dd-trace version and the npm fixture it is installed in. */
const VERSIONS: Array<[string, string]> = [
  ["6.25.0", "otel-vendors"],
  ["6.26.0", "dd-trace-6.26.0"],
  ["6.27.0", "dd-trace-6.27.0"],
];
const RUN_DEADLINE_MS = 30_000;

const servers: Server[] = [];
let ports: { struct: number; agent: number; downstream: number; app: number; ignored: number; ordinary: number };
let structTraces: Buffer[] = [];
let agentRequests: string[] = [];
/** The requests the no-op store app sent to its two receivers, with their headers. */
let received: Array<{ port: number; path: string; headers: IncomingMessage["headers"] }> = [];

function body(req: IncomingMessage): Promise<Buffer> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => resolve(Buffer.concat(chunks)));
  });
}

async function listen(server: Server): Promise<number> {
  servers.push(server);
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return (server.address() as AddressInfo).port;
}

async function freePort(): Promise<number> {
  const server = createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address() as AddressInfo;
  await new Promise<void>((resolve) => server.close(() => resolve()));
  return port;
}

beforeAll(async () => {
  if (!registerSupported) return;
  await promisify(execFile)("npm", ["run", "build"], { cwd: packageDir, timeout: 120_000 });
  ports = {
    struct: await listen(
      createServer(async (req, res) => {
        const payload = await body(req);
        if (req.url === "/v1/traces") structTraces.push(payload);
        res.end("{}");
      })
    ),
    agent: await listen(
      createServer(async (req, res) => {
        await body(req);
        agentRequests.push(`${req.method} ${req.url}`);
        res.setHeader("content-type", "application/json");
        res.end(req.url?.startsWith("/v0.4/traces") ? '{"rate_by_service":{}}' : "{}");
      })
    ),
    downstream: await listen(createServer((req, res) => req.resume().on("end", () => res.end("ok")))),
    app: await freePort(),
    ignored: 0,
    ordinary: 0,
  };
  for (const name of ["ignored", "ordinary"] as const) {
    const server = createServer((req, res) =>
      req.resume().on("end", () => {
        received.push({ port: ports[name], path: req.url ?? "", headers: req.headers });
        res.end(`ok ${req.url}`);
      })
    );
    ports[name] = await listen(server);
  }
}, 130_000);

afterAll(async () => {
  for (const server of servers) {
    server.closeAllConnections?.();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});

function request(path: string): Promise<void> {
  return new Promise((resolve, reject) => {
    httpGet(`http://127.0.0.1:${ports.app}${path}`, { agent: false }, (res) => {
      res.resume();
      res.on("end", () => (res.statusCode === 200 ? resolve() : reject(new Error(`${path}: ${res.statusCode}`))));
    }).on("error", reject);
  });
}

/** Runs the app with these preloads, makes 20 requests, waits past dd-trace's flushes, and stops it. */
async function run(preloads: Array<"dd-trace" | "struct">, ddTraceInit?: string): Promise<{ spans: DecodedSpan[]; agent: string[] }> {
  structTraces = [];
  agentRequests = [];
  const files = { "dd-trace": ddTraceInit ?? "", struct: `${packageDir}/dist/commonjs/register.js` };
  const child = spawn(process.execPath, [...preloads.flatMap((name) => ["-r", files[name]]), app], {
    env: {
      PATH: process.env.PATH,
      DD_TRACE_AGENT_URL: `http://127.0.0.1:${ports.agent}`,
      DD_SERVICE: "checkout",
      DD_ENV: "test",
      DD_TRACE_STARTUP_LOGS: "false",
      DD_TRACE_FLUSH_INTERVAL: "200",
      DD_INSTRUMENTATION_TELEMETRY_ENABLED: "true",
      DD_TELEMETRY_HEARTBEAT_INTERVAL: "1",
      DD_REMOTE_CONFIGURATION_ENABLED: "false",
      DD_RUNTIME_METRICS_ENABLED: "false",
      DD_PROFILING_ENABLED: "false",
      STRUCT_INGEST_KEY: "pk-test",
      STRUCT_INGEST_URL: `http://127.0.0.1:${ports.struct}`,
      STRUCT_SDK_DIR: packageDir,
      STRUCT_LOADED: preloads.includes("struct") ? "1" : "0",
      APP_PORT: String(ports.app),
      DOWNSTREAM_PORT: String(ports.downstream),
      STRUCT_PORT: String(ports.struct),
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  child.stdout.on("data", (chunk) => (output += chunk));
  child.stderr.on("data", (chunk) => (output += chunk));
  const exited = new Promise<number | null>((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code) => resolve(code));
  });
  exited.catch(() => undefined);
  const deadline = setTimeout(() => child.kill("SIGKILL"), RUN_DEADLINE_MS);
  try {
    await Promise.race([
      new Promise<void>((resolve) =>
        child.stdout.on("data", () => {
          if (output.includes("ready")) resolve();
        })
      ),
      exited.then((code) => {
        throw new Error(`app exited with ${code} before it was ready: ${output}`);
      }),
    ]);
    for (let i = 0; i < 20; i++) await request("/work");
    // Past dd-trace's 200 ms trace flush and 1 s telemetry heartbeat, and Struct's 1 s batch delay.
    await new Promise((resolve) => setTimeout(resolve, 2_500));
    await request("/exit");
    expect(await exited, output).toBe(0);
  } finally {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await exited.catch(() => undefined);
  }
  await new Promise((resolve) => setTimeout(resolve, 500));
  return { spans: structTraces.flatMap((payload) => itemsOf(decodeTraces(payload))), agent: agentRequests };
}

/** Whether a span Struct recorded is of a request to dd-trace's agent. */
function toAgent(span: DecodedSpan): boolean {
  return Object.values(span.attributes).some((value) => value === ports.agent || (typeof value === "string" && value.includes(`:${ports.agent}`)));
}

/** What identifies a Struct span apart from its ids and timing, with whether it has a parent. */
function signature(span: DecodedSpan): string {
  const a = span.attributes;
  return [span.name, a["http.request.method"] ?? a["http.method"] ?? "", a["url.full"] ?? a["http.url"] ?? a["url.path"] ?? a["http.target"] ?? "", a["server.port"] ?? "", a["http.response.status_code"] ?? a["http.status_code"] ?? "", span.parentSpanId ? "child" : "root"].join(" | ");
}

function signatures(spans: DecodedSpan[]): Record<string, number> {
  const counts: Record<string, number> = {};
  for (const span of spans) counts[signature(span)] = (counts[signature(span)] ?? 0) + 1;
  return counts;
}

describe.skipIf(!nodeAtLeast(22) || !registerSupported)("dd-trace's own requests under Struct's preload", () => {
  let alone: Record<string, number>;

  beforeAll(async () => {
    const { spans, agent } = await run(["struct"]);
    expect(agent).toEqual([]);
    alone = signatures(spans);
    // The app's own work: 20 requests, each a server span with its two downstream calls.
    const work = spans.filter((span) => span.parentSpanId === "" && Object.values(span.attributes).some((value) => typeof value === "string" && value.endsWith("/work")));
    expect(work).toHaveLength(20);
    for (const root of work) expect(spans.filter((span) => span.parentSpanId === root.spanId)).toHaveLength(2);
  }, 60_000);

  for (const [version, fixture] of VERSIONS) {
    it(`dd-trace ${version}: no span for its agent requests, and the app's spans as without dd-trace`, async () => {
      const vendor = createRequire(fileURLToPath(new URL(`../fixtures/${fixture}/package.json`, import.meta.url)));
      expect((vendor("dd-trace/package.json") as { version: string }).version).toBe(version);
      const init = vendor.resolve("dd-trace/init");
      for (const preloads of [["dd-trace", "struct"], ["struct", "dd-trace"]] as const) {
        const label = `${version}, ${preloads.join(" first, then ")}`;
        const { spans, agent } = await run([...preloads], init);
        // dd-trace did make its own requests: trace uploads and telemetry.
        expect(agent.filter((r) => r.startsWith("PUT /v0.4/traces")).length, label).toBeGreaterThan(0);
        expect(agent.filter((r) => r.includes("telemetry")).length, label).toBeGreaterThan(0);
        expect(spans.filter(toAgent).map(signature), label).toEqual([]);
        expect(signatures(spans), label).toEqual(alone);
      }
    }, 120_000);
  }
});

/** The OpenTelemetry headers an instrumentation injects into an outgoing request. */
const PROPAGATION = ["traceparent", "tracestate", "baggage"];

/** Runs the no-op store app once with these preload flags and returns what it printed and what Struct got. */
async function runNoopApp(flags: string[], ddTraceDir: string): Promise<{ results: Record<string, unknown>; spans: DecodedSpan[] }> {
  structTraces = [];
  received = [];
  const child = spawn(process.execPath, [...flags, noopApp], {
    env: {
      PATH: process.env.PATH,
      DD_TRACE_AGENT_URL: `http://127.0.0.1:${ports.agent}`,
      DD_TRACE_STARTUP_LOGS: "false",
      DD_INSTRUMENTATION_TELEMETRY_ENABLED: "false",
      DD_REMOTE_CONFIGURATION_ENABLED: "false",
      DD_RUNTIME_METRICS_ENABLED: "false",
      STRUCT_INGEST_KEY: "pk-test",
      STRUCT_INGEST_URL: `http://127.0.0.1:${ports.struct}`,
      STRUCT_SDK_DIR: packageDir,
      DD_TRACE_DIR: ddTraceDir,
      IGNORED_URL: `http://127.0.0.1:${ports.ignored}`,
      ORDINARY_URL: `http://127.0.0.1:${ports.ordinary}`,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  child.stdout.on("data", (chunk) => (output += chunk));
  child.stderr.on("data", (chunk) => (output += chunk));
  const deadline = setTimeout(() => child.kill("SIGKILL"), RUN_DEADLINE_MS);
  const [code] = (await once(child, "exit")) as [number | null];
  clearTimeout(deadline);
  expect(code, output).toBe(0);
  await new Promise((resolve) => setTimeout(resolve, 300));
  const line = output.trim().split("\n").at(-1) ?? "";
  return { results: JSON.parse(line) as Record<string, unknown>, spans: structTraces.flatMap((payload) => itemsOf(decodeTraces(payload))) };
}

/** Whether a span Struct recorded is of a request to this port. */
function toPort(span: DecodedSpan, port: number): boolean {
  return Object.values(span.attributes).some((value) => value === port || (typeof value === "string" && value.includes(`:${port}/`)));
}

describe.skipIf(!nodeAtLeast(22) || !registerSupported)("requests in dd-trace's no-op store under Struct's preload", () => {
  it("skips node:http and fetch requests in the store, in both startup forms and load orders, and keeps the rest", async () => {
    const vendor = createRequire(fileURLToPath(new URL("../fixtures/dd-trace-6.27.0/package.json", import.meta.url)));
    const ddTraceDir = fileURLToPath(new URL("../fixtures/dd-trace-6.27.0/node_modules/dd-trace/", import.meta.url));
    const ddRequire = vendor.resolve("dd-trace/init");
    const ddImport = pathToFileURL(`${ddTraceDir}initialize.mjs`).href;
    const structRequire = `${packageDir}/dist/commonjs/register.js`;
    const structImport = pathToFileURL(`${packageDir}/dist/esm/register.js`).href;
    const runs: Array<[string, string[]]> = [
      ["--require, dd-trace first", ["-r", ddRequire, "-r", structRequire]],
      ["--require, Struct first", ["-r", structRequire, "-r", ddRequire]],
      ["--import, dd-trace first", ["--import", ddImport, "--import", structImport]],
      ["--import, Struct first", ["--import", structImport, "--import", ddImport]],
    ];
    for (const [label, flags] of runs) {
      const { results, spans } = await runNoopApp(flags, ddTraceDir);
      // Every request got its answer, unchanged.
      expect(results.noop, label).toEqual([
        [[200, "ok /noop-http"], [200, "ok /noop-fetch"]],
        [[200, "ok /noop-timer-http"], [200, "ok /noop-timer-fetch"]],
      ]);
      expect(results.alongside, label).toEqual([[200, "ok /alongside-http"], [200, "ok /alongside-fetch"]]);
      expect(results.after, label).toEqual([[200, "ok /after-http"], [200, "ok /after-fetch"]]);

      // In the store: no Struct span, no propagation header, and the caller's own header kept.
      const inStore = received.filter((r) => r.port === ports.ignored);
      expect(inStore.map((r) => r.path).sort(), label).toEqual(["/noop-fetch", "/noop-http", "/noop-timer-fetch", "/noop-timer-http"]);
      for (const r of inStore) {
        expect(PROPAGATION.filter((name) => name in r.headers), `${label}: ${r.path}`).toEqual([]);
        expect(r.headers["x-app"], `${label}: ${r.path}`).toBe(r.path.slice(1));
      }
      expect(spans.filter((span) => toPort(span, ports.ignored)).map((span) => span.name), label).toEqual([]);

      // Outside it: a Struct client span each, the OpenTelemetry parent's children, with its
      // trace context and baggage propagated.
      const outside = received.filter((r) => r.port === ports.ordinary);
      expect(outside.map((r) => r.path).sort(), label).toEqual(["/after-fetch", "/after-http", "/alongside-fetch", "/alongside-http"]);
      for (const r of outside) {
        expect(r.headers.traceparent, `${label}: ${r.path}`).toBeDefined();
        expect(r.headers.baggage, `${label}: ${r.path}`).toContain("checkout=1");
        expect(r.headers["x-app"], `${label}: ${r.path}`).toBe(r.path.slice(1));
      }
      const parent = spans.find((span) => span.spanId === results.parent);
      expect(parent?.name, label).toBe("parent");
      const clients = spans.filter((span) => toPort(span, ports.ordinary));
      expect(clients, label).toHaveLength(4);
      for (const span of clients) {
        expect([span.traceId, span.parentSpanId], label).toEqual([parent!.traceId, parent!.spanId]);
      }
    }
  }, 120_000);
});
