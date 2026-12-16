/**
 * In either preload order, dd-trace 6.25.0 leaves Struct's requests untraced and adds
 * no trace headers. The application's spans stay the same with Struct enabled.
 * The first test checks the location of the no-op store used by `src/untraced.ts`.
 * All requests stay on fixed local ports.
 */
import { execFile, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { createServer, get as httpGet, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { fixtureRequire, fixtureVersion, nodeAtLeast } from "../helpers/otel-host.js";

const packageDir = fileURLToPath(new URL("../..", import.meta.url));
const app = fileURLToPath(new URL("../helpers/dd-trace-app.cjs", import.meta.url));
const vendors = fixtureRequire("otel-vendors");
const [major, minor, patch] = process.versions.node.split(".").map(Number) as [number, number, number];
const registerSupported =
  major >= 26 ||
  (major === 25 && minor >= 1) ||
  (major === 24 && (minor > 11 || (minor === 11 && patch >= 1))) ||
  (major === 22 && (minor > 22 || (minor === 22 && patch >= 3)));

/** The trace headers dd-trace injects with its default propagation styles. */
const TRACE_HEADERS = [
  "traceparent",
  "tracestate",
  "x-datadog-trace-id",
  "x-datadog-parent-id",
  "x-datadog-sampling-priority",
  "x-datadog-tags",
];

interface DdSpan {
  name: string;
  resource: string;
  service: string;
  type?: string;
  trace_id: unknown;
  span_id: unknown;
  parent_id: unknown;
  error?: number;
  meta: Record<string, string>;
  metrics: Record<string, number>;
}

interface IngestRequest {
  method: string;
  path: string;
  headers: IncomingMessage["headers"];
  at: number;
  status: number | "unanswered";
  /** SHA-256 of the body: a retried batch sends the same bytes again. */
  digest: string;
}

/** The OTLP export paths, which retry. */
const EXPORTS = ["/v1/traces", "/v1/logs", "/v1/metrics"];
/** A whole app run, from spawn to exit, is stopped after this. */
const RUN_DEADLINE_MS = 30_000;

const servers: Server[] = [];
let ports: { struct: number; agent: number; downstream: number; app: number };
let ingest: IngestRequest[] = [];
/**
 * With it set, each export batch (told apart by its bytes) is answered 503 with `Retry-After: 1` the
 * first time, left unanswered the second, and answered 200 from then on.
 */
let failFirstAttempts = false;
let agentSpans: DdSpan[] = [];

function body(req: IncomingMessage): Promise<Buffer> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => resolve(Buffer.concat(chunks)));
  });
}

async function listen(server: Server, port = 0): Promise<number> {
  servers.push(server);
  server.listen(port, "127.0.0.1");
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
  const { decode } = vendors("@msgpack/msgpack") as { decode(data: Uint8Array, options?: object): unknown };
  ports = {
    struct: await listen(
      createServer(async (req, res) => {
        const digest = createHash("sha256").update(await body(req)).digest("hex");
        const path = req.url ?? "";
        const attempt = ingest.filter((r) => r.path === path && r.digest === digest).length + 1;
        const record: IngestRequest = { method: req.method ?? "", path, headers: req.headers, at: Date.now(), status: 200, digest };
        ingest.push(record);
        if (failFirstAttempts && EXPORTS.includes(path) && attempt <= 2) {
          if (attempt === 2) {
            record.status = "unanswered";
            return;
          }
          record.status = 503;
          res.writeHead(503, { "retry-after": "1" });
        }
        res.end("{}");
      })
    ),
    agent: await listen(
      createServer(async (req, res) => {
        const payload = await body(req);
        if (req.url?.startsWith("/v0.4/traces") && payload.length > 0) {
          for (const trace of decode(payload, { useBigInt64: true }) as DdSpan[][]) agentSpans.push(...trace);
        }
        res.setHeader("content-type", "application/json");
        res.end(req.url?.startsWith("/v0.4/traces") ? '{"rate_by_service":{}}' : "{}");
      })
    ),
    downstream: await listen(createServer((req, res) => req.resume().on("end", () => res.end("ok")))),
    app: await freePort(),
  };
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

/** The requests the first test makes: work, flushes and Observations requests, then an idle wait. */
async function driveApp(): Promise<void> {
  for (let i = 0; i < 20; i++) await request("/work");
  for (const path of ["/flush", "/flush-await", "/observations"]) {
    for (let i = 0; i < 3; i++) await request(path);
  }
  // Past the batch processors' 1 s delay, so exports run while the app is idle as well as at exit.
  await new Promise((resolve) => setTimeout(resolve, 1_500));
}

/**
 * Runs the app once with these preloads, makes `drive`'s requests, and returns what Datadog and
 * Struct's ingest received. Whatever fails, the child is stopped and awaited before this returns.
 */
async function run(
  preloads: Array<"dd-trace" | "struct">,
  drive: () => Promise<void> = driveApp
): Promise<{ spans: DdSpan[]; ingest: IngestRequest[] }> {
  ingest = [];
  agentSpans = [];
  const files = { "dd-trace": vendors.resolve("dd-trace/init"), struct: `${packageDir}/dist/commonjs/register.js` };
  const child = spawn(process.execPath, [...preloads.flatMap((name) => ["-r", files[name]]), app], {
    env: {
      PATH: process.env.PATH,
      DD_TRACE_AGENT_URL: `http://127.0.0.1:${ports.agent}`,
      DD_SERVICE: "checkout",
      DD_ENV: "test",
      DD_VERSION: "1",
      DD_TRACE_STARTUP_LOGS: "false",
      DD_INSTRUMENTATION_TELEMETRY_ENABLED: "false",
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
    await drive();
    await request("/exit");
    expect(await exited, output).toBe(0);
  } finally {
    clearTimeout(deadline);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await exited.catch(() => undefined);
  }
  await new Promise((resolve) => setTimeout(resolve, 500));
  return { spans: agentSpans, ingest };
}

/** What identifies a span apart from its ids and timing, with whether it has a parent. */
function signature(span: DdSpan): string {
  return [
    span.name,
    span.resource,
    span.service,
    span.type ?? "",
    span.meta["span.kind"] ?? "",
    span.meta["http.url"] ?? "",
    span.meta["http.method"] ?? "",
    span.meta["http.status_code"] ?? "",
    span.meta["out.host"] ?? "",
    span.metrics["network.destination.port"] ?? span.metrics["tcp.remote.port"] ?? "",
    span.error ?? 0,
    BigInt(span.parent_id as bigint) === 0n ? "root" : "child",
  ].join(" | ");
}

/** Whether a Datadog span is of a request to Struct's ingest. */
function toStruct(span: DdSpan): boolean {
  return (
    Object.values(span.meta).some((value) => value.includes(`:${ports.struct}`)) ||
    Object.values(span.metrics).includes(ports.struct)
  );
}

function signatures(spans: DdSpan[]): Record<string, number> {
  const counts: Record<string, number> = {};
  for (const span of spans) counts[signature(span)] = (counts[signature(span)] ?? 0) + 1;
  return counts;
}

describe.skipIf(!nodeAtLeast(22) || !registerSupported)("Struct's own requests under dd-trace 6.25.0", () => {
  it("finds dd-trace's no-op store where untraced() looks for it", () => {
    expect(fixtureVersion("otel-vendors", "dd-trace")).toBe("6.25.0");
    const core = vendors("dd-trace/packages/datadog-core") as { storage?: (name: string) => { run?: unknown } };
    expect(vendors.resolve("dd-trace/packages/datadog-core")).toMatch(/[\\/]node_modules[\\/]dd-trace[\\/]packages[\\/]datadog-core[\\/]index\.js$/);
    expect(typeof core.storage).toBe("function");
    expect(typeof core.storage!("legacy").run).toBe("function");
  });

  it("gives Datadog the same spans as without Struct, and Struct's requests no span and no trace headers", async () => {
    const alone = await run(["dd-trace"]);
    expect(alone.ingest).toEqual([]);
    const expected = signatures(alone.spans);
    // The app's own work is all there: 30 requests, each a root span with its downstream calls.
    expect(alone.spans.filter((span) => span.name === "web.request")).toHaveLength(30);

    for (const preloads of [["dd-trace", "struct"], ["struct", "dd-trace"]] as const) {
      const { spans, ingest: received } = await run([...preloads]);
      expect(signatures(spans), preloads.join(" first, then ")).toEqual(expected);
      expect(spans.filter(toStruct).map(signature)).toEqual([]);

      const paths = new Set(received.map((r) => r.path));
      for (const path of ["/v1/traces", "/v1/logs", "/v1/metrics", "/v1/observations/config", "/v1/observations/descriptors/test", "/v1/observations/batches"]) {
        expect(paths, path).toContain(path);
      }
      for (const r of received) {
        expect(TRACE_HEADERS.filter((name) => name in r.headers), `${r.method} ${r.path}`).toEqual([]);
      }

      // A flush started inside a request leaves that request's trace whole: its downstream call is
      // the request span's child, in the same trace.
      for (const route of ["/flush", "/flush-await", "/observations"]) {
        const roots = spans.filter((span) => span.name === "web.request" && span.meta["http.url"]?.endsWith(route));
        expect(roots).toHaveLength(3);
        for (const root of roots) {
          const children = spans.filter((span) => span.parent_id === root.span_id && span.name === "http.request");
          expect(children.map((span) => [span.trace_id, span.meta["http.url"]])).toEqual([
            [root.trace_id, `http://127.0.0.1:${ports.downstream}/after-${route.slice(1)}`],
          ]);
        }
      }
    }
  }, 120_000);

  it("keeps a retried export untraced on every attempt: a 503, an attempt with no answer, then delivery", async () => {
    failFirstAttempts = true;
    try {
      for (const preloads of [["dd-trace", "struct"], ["struct", "dd-trace"]] as const) {
        const label = preloads.join(" first, then ");
        let flushed = 0;
        const { spans, ingest: received } = await run([...preloads], async () => {
          await request("/work");
          await request("/flush-retry");
          flushed = Date.now();
        });

        // Every batch sent while the app ran (the flush's, and any the batch processors started): refused, then unanswered, then delivered inside its 10 s budget.
        for (const path of EXPORTS) {
          const batches = [...new Set(received.filter((r) => r.path === path && r.at < flushed).map((r) => r.digest))];
          expect(batches.length, `${label}: ${path}`).toBeGreaterThan(0);
          for (const digest of batches) {
            const attempts = received.filter((r) => r.path === path && r.digest === digest);
            expect(attempts.map((r) => r.status), `${label}: ${path}`).toEqual([503, "unanswered", 200]);
            expect(attempts[2].at - attempts[0].at, `${label}: ${path}`).toBeLessThan(10_000);
          }
        }
        for (const r of received) {
          expect(TRACE_HEADERS.filter((name) => name in r.headers), `${label}: ${r.method} ${r.path}`).toEqual([]);
        }
        expect(spans.filter(toStruct).map(signature), label).toEqual([]);

        // The request that flushed keeps both of its downstream calls, the one that ran during the
        // retries and the one after, as children in its trace.
        const roots = spans.filter((span) => span.name === "web.request" && span.meta["http.url"]?.endsWith("/flush-retry"));
        expect(roots, label).toHaveLength(1);
        const children = spans.filter((span) => span.parent_id === roots[0].span_id && span.name === "http.request");
        expect(children.map((span) => [span.trace_id, span.meta["http.url"]]).sort(), label).toEqual([
          [roots[0].trace_id, `http://127.0.0.1:${ports.downstream}/after-flush-retry`],
          [roots[0].trace_id, `http://127.0.0.1:${ports.downstream}/during-flush-retry`],
        ]);
      }
    } finally {
      failFirstAttempts = false;
    }
  }, 120_000);
});
