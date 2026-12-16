/**
 * Only Struct's own sends run inside the no-op store of each loaded copy of dd-trace.
 * These tests use a fake store in `require.cache`. The opt-in integration test in
 * `test/otel-vendors/dd-trace-own-requests.test.ts` runs the real library.
 */
import { AsyncLocalStorage } from "node:async_hooks";
import * as diagnostics from "node:diagnostics_channel";
import { createServer, type Server } from "node:http";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { context } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { isTracingSuppressed } from "@opentelemetry/core";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { BasicTracerProvider } from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { nodeHttp } from "../src/observations/runtime/http.js";
import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../src/otel-factories.js";
import { insideDdTraceNoop, resetUntracedForTests, untraced } from "../src/untraced.js";
import { OtlpSink } from "./helpers/otlp-sink.js";

type Store = { noop?: boolean; span?: string };

const cache = createRequire(import.meta.url).cache as Record<string, unknown>;
const added: string[] = [];

/** Puts a module at `file` into `require.cache` with `exports`, removed after the test. */
function loadFake(file: string, exports: unknown): void {
  cache[file] = { id: file, filename: file, loaded: true, exports };
  added.push(file);
}

/** The store module of a fake dd-trace installed under `app`, backed by a real AsyncLocalStorage. */
function fakeDdTrace(app: string): AsyncLocalStorage<Store> {
  const legacy = new AsyncLocalStorage<Store>();
  const root = join(tmpdir(), app, "node_modules", "dd-trace");
  loadFake(join(root, "index.js"), {});
  loadFake(join(root, "packages", "datadog-core", "index.js"), {
    storage: (name: string) => (name === "legacy" ? legacy : new AsyncLocalStorage()),
  });
  return legacy;
}

afterEach(() => {
  for (const file of added.splice(0)) delete cache[file];
  resetUntracedForTests();
  vi.restoreAllMocks();
});

describe("untraced without dd-trace", () => {
  it("calls the send directly: same result, same context, same error", () => {
    const app = new AsyncLocalStorage<string>();
    expect(app.run("request", () => untraced(() => app.getStore()))).toBe("request");
    const failure = new Error("refused");
    expect(() =>
      untraced(() => {
        throw failure;
      })
    ).toThrow(failure);
  });
});

describe("untraced with dd-trace loaded", () => {
  it("runs the send and what it starts in the no-op store, and the caller's work outside it", async () => {
    const legacy = fakeDdTrace("one");
    const seen: Array<Store | undefined> = [];
    await legacy.run({ span: "customer request" }, async () => {
      const sent = untraced(() => {
        seen.push(legacy.getStore());
        return new Promise<void>((resolve) =>
          setTimeout(() => {
            seen.push(legacy.getStore());
            resolve();
          }, 1)
        );
      });
      seen.push(legacy.getStore());
      await sent;
      seen.push(legacy.getStore());
    });
    // The send, the caller right after it, the send's timer, the caller after awaiting it.
    expect(seen).toEqual([{ noop: true }, { span: "customer request" }, { noop: true }, { span: "customer request" }]);
  });

  it("finds a dd-trace loaded after the first send, and every copy loaded", () => {
    const first = new AsyncLocalStorage<Store>();
    expect(untraced(() => first.getStore())).toBeUndefined();
    const one = fakeDdTrace("one");
    const two = fakeDdTrace("two");
    expect(untraced(() => [one.getStore(), two.getStore()])).toEqual([{ noop: true }, { noop: true }]);
  });

  it("runs the send as before, and says so once, when dd-trace's store isn't where 6.25.0 keeps it", () => {
    const debug = vi.fn();
    const root = join(tmpdir(), "moved", "node_modules", "dd-trace");
    loadFake(join(root, "index.js"), {});
    expect(untraced(() => "sent", debug)).toBe("sent");
    loadFake(join(root, "packages", "datadog-core", "index.js"), { storage: "not a function" });
    expect(untraced(() => "sent again", debug)).toBe("sent again");
    expect(debug).toHaveBeenCalledTimes(1);
    expect(debug.mock.calls[0][0]).toContain("dd-trace may trace Struct's own requests");
  });

  it("still uses a working copy, and says once that another copy's store has moved", () => {
    const debug = vi.fn();
    const working = fakeDdTrace("working");
    loadFake(join(tmpdir(), "moved", "node_modules", "dd-trace", "index.js"), {});
    expect(untraced(() => working.getStore(), debug)).toEqual({ noop: true });
    loadFake(join(tmpdir(), "later", "node_modules", "dd-trace", "index.js"), {});
    expect(untraced(() => working.getStore(), debug)).toEqual({ noop: true });
    expect(debug).toHaveBeenCalledTimes(1);
    expect(debug.mock.calls[0][0]).toContain("dd-trace may trace Struct's own requests");
  });

  it("logs nothing when every loaded copy's store is where 6.25.0 keeps it", () => {
    const debug = vi.fn();
    const one = fakeDdTrace("one");
    loadFake(join(tmpdir(), "one", "node_modules", "dd-trace", "node_modules", "dep", "index.js"), {});
    expect(untraced(() => one.getStore(), debug)).toEqual({ noop: true });
    expect(debug).not.toHaveBeenCalled();
  });

  it("sends once when the store fails before running it, and keeps the send's own error", () => {
    const root = join(tmpdir(), "broken", "node_modules", "dd-trace", "packages", "datadog-core", "index.js");
    loadFake(root, {
      storage: () => ({
        run: () => {
          throw new Error("store broke");
        },
      }),
    });
    const send = vi.fn(() => "sent");
    expect(untraced(send)).toBe("sent");
    expect(send).toHaveBeenCalledTimes(1);

    resetUntracedForTests();
    fakeDdTrace("working");
    delete cache[root];
    const failure = new Error("refused");
    const failing = vi.fn(() => {
      throw failure;
    });
    expect(() => untraced(failing)).toThrow(failure);
    expect(failing).toHaveBeenCalledTimes(1);
  });
});

describe("insideDdTraceNoop: dd-trace's own requests", () => {
  const global = globalThis as { _ddtrace?: unknown };
  afterEach(() => {
    delete global._ddtrace;
  });

  it("is false without dd-trace, even inside a store that says noop", () => {
    const legacy = fakeDdTrace("unloaded");
    expect(insideDdTraceNoop()).toBe(false);
    expect(legacy.run({ noop: true }, () => insideDdTraceNoop())).toBe(false);
  });

  it("is true only inside dd-trace's no-op store, and for what that store starts", async () => {
    const legacy = fakeDdTrace("one");
    global._ddtrace = {};
    expect(insideDdTraceNoop()).toBe(false);
    expect(legacy.run({ span: "customer request" }, () => insideDdTraceNoop())).toBe(false);
    expect(legacy.run({ noop: true }, () => insideDdTraceNoop())).toBe(true);
    const later = await legacy.run({ noop: true }, () => new Promise<boolean>((resolve) => setTimeout(() => resolve(insideDdTraceNoop()), 1)));
    expect(later).toBe(true);
    // A customer request started from dd-trace's own callback gets a store of its own again.
    expect(legacy.run({ noop: true }, () => legacy.run({ span: "customer request" }, () => insideDdTraceNoop()))).toBe(false);
  });

  it("reads dd-trace's handle the way dd-trace does, when the copy has one", () => {
    const handle = { noop: true };
    const store = { run: (_store: unknown, fn: () => unknown) => fn(), getHandle: () => handle, getStore: () => ({ noop: false }) };
    loadFake(join(tmpdir(), "handle", "node_modules", "dd-trace", "packages", "datadog-core", "index.js"), { storage: () => store });
    global._ddtrace = {};
    expect(insideDdTraceNoop()).toBe(true);
    handle.noop = false;
    expect(insideDdTraceNoop()).toBe(false);
  });

  it("looks the stores up again when dd-trace's tracer changes, and only then", () => {
    global._ddtrace = {};
    expect(insideDdTraceNoop()).toBe(false);
    const legacy = fakeDdTrace("late");
    // The same tracer: the earlier lookup, which found no store, stands.
    expect(legacy.run({ noop: true }, () => insideDdTraceNoop())).toBe(false);
    global._ddtrace = {};
    expect(legacy.run({ noop: true }, () => insideDdTraceNoop())).toBe(true);
  });

  it("is false, and never throws, when a store throws or has no reader", () => {
    loadFake(join(tmpdir(), "throws", "node_modules", "dd-trace", "packages", "datadog-core", "index.js"), {
      storage: () => ({
        run: (_store: unknown, fn: () => unknown) => fn(),
        getHandle: () => {
          throw new Error("store broke");
        },
      }),
    });
    loadFake(join(tmpdir(), "bare", "node_modules", "dd-trace", "packages", "datadog-core", "index.js"), {
      storage: () => ({ run: (_store: unknown, fn: () => unknown) => fn() }),
    });
    global._ddtrace = {};
    expect(insideDdTraceNoop()).toBe(false);
    // The copy with no reader alone: the throwing copy, found first, no longer stops the loop.
    delete cache[join(tmpdir(), "throws", "node_modules", "dd-trace", "packages", "datadog-core", "index.js")];
    resetUntracedForTests();
    expect(insideDdTraceNoop()).toBe(false);
  });
});

describe("Struct's own requests with dd-trace loaded", () => {
  let sink: OtlpSink;
  const starts: Array<{ path: string; store: Store | undefined; suppressed: boolean }> = [];
  let legacy: AsyncLocalStorage<Store>;
  const onStart = (message: unknown) => {
    const request = (message as { request: { path: string } }).request;
    starts.push({ path: request.path, store: legacy.getStore(), suppressed: isTracingSuppressed(context.active()) });
  };

  beforeEach(async () => {
    sink = await OtlpSink.start();
    starts.length = 0;
    legacy = fakeDdTrace("app");
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
    diagnostics.subscribe("http.client.request.start", onStart);
  });

  afterEach(async () => {
    diagnostics.unsubscribe("http.client.request.start", onStart);
    context.disable();
    await sink.close();
  });

  it("sends all three OTLP exports in the no-op store, from inside a customer request", async () => {
    const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
    const tracerProvider = new BasicTracerProvider({ spanProcessors: [structSpanProcessor(options)] });
    const loggerProvider = new LoggerProvider({ processors: [structLogRecordProcessor(options)] });
    const meterProvider = new MeterProvider({ readers: [structMetricReader(options)] });
    tracerProvider.getTracer("checkout").startSpan("charge card").end();
    loggerProvider.getLogger("checkout").emit({ body: "card declined" });
    meterProvider.getMeter("checkout").createCounter("orders").add(1);

    try {
      await legacy.run({ span: "customer request" }, async () => {
        await Promise.all([tracerProvider.forceFlush(), loggerProvider.forceFlush(), meterProvider.forceFlush()]);
        expect(legacy.getStore()).toEqual({ span: "customer request" });
      });
    } finally {
      await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]);
    }

    const exports = starts.filter((start) => start.path.startsWith("/v1/"));
    expect(exports.map((start) => start.path).sort()).toEqual(["/v1/logs", "/v1/metrics", "/v1/traces"]);
    for (const start of exports) expect(start.store).toEqual({ noop: true });
  });

  it("sends the Observations runtime's requests in the no-op store and with tracing suppressed", async () => {
    const server: Server = createServer((req, res) => {
      req.resume();
      req.on("end", () => res.end("{}"));
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const url = `http://127.0.0.1:${(server.address() as { port: number }).port}/v1/observations/config`;
    try {
      const response = await legacy.run({ span: "customer request" }, () =>
        nodeHttp({ method: "GET", url, headers: {}, timeoutMs: 2_000, maxBytes: 1_000 })
      );
      expect(response.status).toBe(200);
    } finally {
      server.closeAllConnections?.();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
    expect(starts).toEqual([{ path: "/v1/observations/config", store: { noop: true }, suppressed: true }]);
  });
});
