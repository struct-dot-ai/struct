/**
 * A self-hosted Next.js app set up as the guide says and stopped with SIGTERM, on every release
 * line `withStruct` supports (`test/fixtures/next-versions`), built with webpack and Turbopack,
 * under `next start` and as the standalone server.
 *
 * Next.js waits for its web server to close, then calls `process.exit()`. Struct sends its data
 * within that wait, so these fail if a release stops waiting.
 */
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer, type AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

import { afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";

import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

const packageDir = fileURLToPath(new URL("../..", import.meta.url));
const fixtures = join(packageDir, "test/fixtures/next-versions");
const lines = (JSON.parse(readFileSync(join(fixtures, "package.json"), "utf8")) as { workspaces: string[] }).workspaces;

const SHAPES = ["next start", "the standalone server"] as const;
type Shape = (typeof SHAPES)[number];

const builds = lines.flatMap((line) => {
  const [major, minor] = line.split(".").map(Number) as [number, number];
  // Production builds with Turbopack start at 15.3.
  const bundlers = major > 15 || minor >= 3 ? ["webpack", "turbopack"] : ["webpack"];
  // Next.js 15 has no --webpack flag: webpack is its default.
  return bundlers.map((bundler) => [line, bundler, major > 15 || bundler === "turbopack" ? [`--${bundler}`] : []] as const);
});

beforeAll(() => {
  execFileSync("npm", ["run", "build"], { cwd: packageDir, stdio: "pipe" });
  const packed = mkdtempSync(join(tmpdir(), "struct-sdk-"));
  const sdk = join(fixtures, "node_modules/@struct-ai/sdk");
  try {
    execFileSync("npm", ["pack", "--ignore-scripts", "--silent", "--pack-destination", packed], { cwd: packageDir, stdio: "pipe" });
    rmSync(sdk, { recursive: true, force: true });
    mkdirSync(sdk, { recursive: true });
    execFileSync("sh", ["-c", 'tar -xzf "$0"/*.tgz --strip-components=1 -C "$1"', packed, sdk]);
  } finally {
    rmSync(packed, { recursive: true, force: true });
  }
}, 180_000);

const ended = (child: ChildProcess) => child.exitCode !== null || child.signalCode !== null;

let sink: OtlpSink;
const children: ChildProcess[] = [];
beforeEach(async () => {
  sink = await OtlpSink.start();
});
afterEach(async () => {
  // A test that failed may not have stopped its app.
  for (const child of children.splice(0)) {
    if (ended(child)) continue;
    child.kill("SIGKILL");
    await once(child, "exit");
  }
  await sink.close();
});

describe.each(builds)("Next.js %s built with %s", (line, bundler, flags) => {
  const app = join(fixtures, line);
  const next = join(app, "node_modules/next/dist/bin/next");
  const nextBin = (): string => {
    try {
      readFileSync(next);
      return next;
    } catch {
      // npm keeps one version in the shared folder.
      return join(fixtures, "node_modules/next/dist/bin/next");
    }
  };
  const distDir = `.next-${bundler}`;
  const env = { PATH: process.env.PATH, HOME: process.env.HOME, NEXT_TELEMETRY_DISABLED: "1", DIST_DIR: distDir };

  beforeAll(() => {
    cpSync(join(fixtures, "app"), app, { recursive: true });
    rmSync(join(app, distDir), { recursive: true, force: true });
    execFileSync(process.execPath, [nextBin(), "build", ...flags], { cwd: app, env, stdio: "pipe" });
  }, 180_000);

  /** Starts the app, sending to `sink` unless `struct` is false. */
  async function start(shape: Shape, struct = true) {
    const probe = createServer().listen(0, "127.0.0.1");
    await once(probe, "listening");
    const port = String((probe.address() as AddressInfo).port);
    probe.close();
    const standalone = join(app, distDir, "standalone", relative(packageDir, app), "server.js");
    const args = shape === "next start" ? [nextBin(), "start", "-p", port, "-H", "127.0.0.1"] : [standalone];
    const child = spawn(process.execPath, args, {
      cwd: app,
      env: {
        ...env,
        PORT: port,
        HOSTNAME: "127.0.0.1",
        ...(struct ? { STRUCT_INGEST_URL: sink.endpoint, STRUCT_INGEST_KEY: "pk-test" } : {}),
      },
      stdio: ["ignore", "pipe", "pipe"],
    });
    children.push(child);
    let output = "";
    for (const stream of [child.stdout, child.stderr]) stream.on("data", (chunk: Buffer) => (output += chunk.toString()));
    const exited = once(child, "exit") as Promise<[number | null, string | null]>;
    // A client that keeps its connection open would hold the server open for some seconds more.
    const get = (path: string) => fetch(`http://127.0.0.1:${port}${path}`, { headers: { connection: "close" } });
    for (let ready = false; !ready; ) {
      if (ended(child)) throw new Error(`the app exited early:\n${output}`);
      // Any answer will do: Next.js 15's standalone output lacks its own 404 page with Turbopack.
      ready = await get("/ready").then(() => true, () => false);
      if (!ready) await sleep(50);
    }
    return {
      checkout: async (id: string, ms = 0) => {
        const response = await get(`/checkout/${id}?ms=${ms}`);
        return ((await response.json()) as { id: string }).id;
      },
      stop: async () => {
        const startedAt = performance.now();
        child.kill("SIGTERM");
        const kill = setTimeout(() => child.kill("SIGKILL"), 20_000);
        const [code, signal] = await exited;
        clearTimeout(kill);
        return { code, signal, ms: performance.now() - startedAt };
      },
    };
  }

  /** What the app does on SIGTERM without Struct. */
  async function ownExit(shape: Shape) {
    const { code, signal } = await (await start(shape, false)).stop();
    return { code, signal };
  }

  /** The orders whose telemetry arrived, by kind. */
  function received() {
    const spans = sink.to("/v1/traces").flatMap((request) => itemsOf(decodeTraces(request.body)));
    const logs = sink.to("/v1/logs").flatMap((request) => itemsOf(decodeLogs(request.body)).map((log) => String(log.body)));
    const orders = (texts: string[], pattern: RegExp) => texts.flatMap((text) => pattern.exec(text)?.[1] ?? []).sort();
    const requests = spans.filter((span) => span.attributes["next.span_type"] === "BaseServer.handleRequest");
    return {
      requests: orders(requests.map((span) => String(span.attributes["http.target"])), /^\/checkout\/(\w+)/),
      agents: orders(spans.map((span) => span.name), /^invoke_agent (\w+)$/),
      sdkLogs: orders(logs, /^sdk (\w+)$/),
      appLogs: orders(logs, /^app (\w+)$/),
      counted: sink
        .to("/v1/metrics")
        .flatMap((request) => itemsOf(decodeMetrics(request.body)))
        .filter((metric) => metric.name === "checkout.orders")
        .reduce((sum, metric) => sum + metric.values.reduce((a, b) => a + b, 0), 0),
    };
  }
  const everythingFor = (ids: string[]) => ({ requests: ids, agents: ids, sdkLogs: ids, appLogs: ids, counted: ids.length });

  it.each(SHAPES)("%s sends the last requests' data, then exits as it does without Struct", async (shape) => {
    const own = await ownExit(shape);
    const server = await start(shape);
    for (const id of ["a", "b", "c"]) await server.checkout(id);
    const { code, signal } = await server.stop();
    expect(received()).toEqual(everythingFor(["a", "b", "c"]));
    expect({ code, signal }).toEqual(own);
  });

  it.each(SHAPES)("%s lets a running request finish, and sends its data too", async (shape) => {
    const server = await start(shape);
    await server.checkout("a");
    const slow = server.checkout("slow", 1_000);
    await sleep(300);
    const stopped = server.stop();
    expect(await slow).toBe("slow");
    await stopped;
    expect(received()).toEqual(everythingFor(["a", "slow"]));
  });

  it("stops within about two seconds, with the same exit code, when Struct never answers", async () => {
    const own = await ownExit("next start");
    const server = await start("next start");
    await server.checkout("a");
    sink.setThen("hang");
    const { code, signal, ms } = await server.stop();
    expect({ code, signal }).toEqual(own);
    expect(ms).toBeLessThan(3_000);
  });
});
