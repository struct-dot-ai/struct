/**
 * struct.flush(), the per-request flush on Vercel, and the send as a web server closes elsewhere.
 *
 * All call forceFlush() on Struct's own components only — the private providers of
 * struct.init() and whatever Struct registers inside the app's providers — never the app's
 * providers and never shutdown(). The deadline only stops the wait; nothing is dropped by it.
 */
import { context, propagation, trace, type Tracer } from "@opentelemetry/api";
import { logs } from "@opentelemetry/api-logs";
import { ExportResultCode, type ExportResult } from "@opentelemetry/core";
import {
  BasicTracerProvider,
  BatchSpanProcessor,
  type ReadableSpan,
  type SpanExporter,
  type SpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { get, Server } from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import {
  DEFAULT_FLUSH_TIMEOUT_MS,
  VERCEL_REQUEST_CONTEXT,
  FlushGate,
  enableRequestFlush,
  flushStructComponents,
  flushTimeout,
  registerFlushable,
  resetFlushablesForTests,
  scheduleRequestFlush,
} from "../src/flush.js";
import {
  setFlushTimeoutForTests,
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "../src/otel-factories.js";
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

type WaitUntilArg = Promise<unknown> | (() => Promise<unknown>);

interface FakeRequestContext {
  waitUntil: (arg: WaitUntilArg) => void;
  scheduled: WaitUntilArg[];
}

function fakeRequestContext(): FakeRequestContext {
  const scheduled: WaitUntilArg[] = [];
  return { scheduled, waitUntil: (arg) => void scheduled.push(arg) };
}

/** Installs a reader the way Vercel's runtime does, returning `current()` per call. */
function installVercelReader(current: () => unknown): void {
  (globalThis as Record<symbol, unknown>)[VERCEL_REQUEST_CONTEXT] = { get: current };
}

function removeVercelReader(): void {
  delete (globalThis as Record<symbol, unknown>)[VERCEL_REQUEST_CONTEXT];
}

function spyComponent(forceFlush: () => Promise<void> = () => Promise.resolve()) {
  return {
    forceFlush: vi.fn(forceFlush),
    shutdown: vi.fn(() => Promise.resolve()),
  };
}

/** A span processor that records its forceFlush and shutdown calls. */
function spyProcessor() {
  return {
    onStart: vi.fn(),
    onEnd: vi.fn(),
    forceFlush: vi.fn(() => Promise.resolve()),
    shutdown: vi.fn(() => Promise.resolve()),
  } satisfies SpanProcessor;
}

const never = (): Promise<void> => new Promise<void>(() => {});

/** The shared OTLP receiver (`helpers/otlp-sink.ts`), seen as paths and decoded log bodies. */
let sink: OtlpSink;
const receiver = {
  get url(): string {
    return sink.endpoint;
  },
  get paths(): string[] {
    return sink.requests.map((request) => request.path);
  },
  /** The body of every log record received, in arrival order. */
  get logBodies(): string[] {
    return sink.to("/v1/logs").flatMap((request) => itemsOf(decodeLogs(request.body)).map((r) => String(r.body)));
  },
  /** Metric names in every `/v1/metrics` request, in arrival order. */
  get metricNames(): string[] {
    return sink.to("/v1/metrics").flatMap((request) => itemsOf(decodeMetrics(request.body)).map((m) => m.name));
  },
  hold: (path: string): (() => void) => sink.hold(path),
};

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function until(condition: () => boolean, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!condition()) {
    if (Date.now() > deadline) throw new Error("condition not met in time");
    await sleep(10);
  }
}

const sdks: StructSDK[] = [];

function initSdk(): StructSDK {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "checkout-api", endpoint: receiver.url });
  sdks.push(sdk);
  return sdk;
}

beforeEach(async () => {
  resetFlushablesForTests();
  removeVercelReader();
  sink = await OtlpSink.start();
});

afterEach(async () => {
  removeVercelReader();
  for (const sdk of sdks.splice(0)) await sdk.shutdown(1000);
  resetFlushablesForTests();
  setFlushTimeoutForTests();
  await sink.close();
});

describe("struct.flush()", () => {
  it("exports what the private providers of struct.init() hold and keeps the SDK running", async () => {
    const sdk = initSdk();
    const spy = spyProcessor();
    sdk.addSpanProcessor(spy);

    await sdk.agent({ name: "checkout" }, async () => "done");
    await sdk.flush();

    expect(receiver.paths).toContain("/v1/traces");
    expect(spy.forceFlush).toHaveBeenCalledTimes(1);
    expect(spy.shutdown).not.toHaveBeenCalled();
    expect(sdk.initialized).toBe(true);

    // Still running: a later agent is exported by a later flush.
    const tracesBefore = sink.to("/v1/traces").length;
    await sdk.agent({ name: "checkout" }, async () => "again");
    await sdk.flush();
    expect(sink.to("/v1/traces").length).toBeGreaterThan(tracesBefore);
  });

  it("calls forceFlush only on Struct's components, never the app's providers, never shutdown", async () => {
    const struct = spyComponent();
    registerFlushable(struct, "log");
    const appProcessor = {
      onStart: vi.fn(),
      onEnd: vi.fn(),
      forceFlush: vi.fn(() => Promise.resolve()),
      shutdown: vi.fn(() => Promise.resolve()),
    };
    const appProvider = new NodeTracerProvider({ spanProcessors: [appProcessor] });
    appProvider.getTracer("app").startSpan("GET /checkout").end();

    await new StructSDK().flush();

    expect(struct.forceFlush).toHaveBeenCalledTimes(1);
    expect(struct.shutdown).not.toHaveBeenCalled();
    expect(appProcessor.forceFlush).not.toHaveBeenCalled();
    expect(appProcessor.shutdown).not.toHaveBeenCalled();
    await appProvider.shutdown();
  });

  it("stops waiting at its timeout and flushes the same component again next time", async () => {
    const hanging = spyComponent(never);
    registerFlushable(hanging, "log");

    const started = Date.now();
    await new StructSDK().flush(100);
    const elapsed = Date.now() - started;

    expect(elapsed).toBeGreaterThanOrEqual(90);
    expect(elapsed).toBeLessThan(1000);
    expect(hanging.shutdown).not.toHaveBeenCalled();

    await new StructSDK().flush(50);
    expect(hanging.forceFlush).toHaveBeenCalledTimes(2);
  });

  it("leaves records no export has taken in their queue for the next flush", async () => {
    // The first export never answers; later ones succeed. A batch processor Struct
    // registered (as the factories register theirs) is never shut down by a flush.
    const exported: string[] = [];
    let calls = 0;
    const exporter: SpanExporter = {
      export(spans: ReadableSpan[], done: (result: ExportResult) => void) {
        calls += 1;
        if (calls === 1) return;
        exported.push(...spans.map((s) => s.name));
        done({ code: ExportResultCode.SUCCESS });
      },
      shutdown: () => Promise.resolve(),
    };
    const processor = new BatchSpanProcessor(exporter, { scheduledDelayMillis: 60_000 });
    registerFlushable(processor, "span");
    const provider = new NodeTracerProvider({ spanProcessors: [processor] });
    const tracer = provider.getTracer("struct-test");

    tracer.startSpan("first").end();
    await new StructSDK().flush(100); // the first export hangs; the wait stops at 100 ms

    tracer.startSpan("second").end(); // queued after the deadline
    await new StructSDK().flush(1000);

    expect(exported).toEqual(["second"]);
    await provider.shutdown().catch(() => undefined);
  });

  it("never rejects, whatever a component does", async () => {
    const healthy = spyComponent();
    registerFlushable({ forceFlush: () => { throw new Error("sync boom"); } }, "log");
    registerFlushable({ forceFlush: () => Promise.reject(new Error("async boom")) }, "metric");
    registerFlushable({ forceFlush: () => undefined as unknown as Promise<void> }, "span");
    registerFlushable(
      Object.defineProperty({}, "forceFlush", {
        get() {
          throw new Error("getter boom");
        },
      }) as { forceFlush(): Promise<void> },
      "log"
    );
    registerFlushable(healthy, "provider");

    await expect(new StructSDK().flush(500)).resolves.toBeUndefined();
    expect(healthy.forceFlush).toHaveBeenCalledTimes(1);
  });

  it("never rejects when the internal logger throws on a timeout", async () => {
    registerFlushable(spyComponent(never), "log");
    const sdk = new StructSDK();
    Object.defineProperty(sdk, "_internalLogger", {
      value: {
        info: () => { throw new Error("log boom"); },
        warn: () => { throw new Error("log boom"); },
        debug: () => { throw new Error("log boom"); },
      },
    });
    await expect(sdk.flush(20)).resolves.toBeUndefined();
  });

  it("resolves at once with nothing to flush: before init and after shutdown", async () => {
    const sdk = new StructSDK();
    await expect(sdk.flush()).resolves.toBeUndefined();

    sdk.init({ ingestKey: "pk-test", endpoint: receiver.url });
    const spy = spyProcessor();
    sdk.addSpanProcessor(spy);
    await sdk.shutdown(1000);
    spy.forceFlush.mockClear();

    await sdk.flush();
    expect(spy.forceFlush).not.toHaveBeenCalled();
  });

  it("reports a gated wait that expired as not finished", async () => {
    registerFlushable({ forceFlush: () => Promise.resolve(), flushWithin: () => Promise.resolve(false) }, "provider");
    registerFlushable(spyComponent(), "log");
    await expect(flushStructComponents(1_000)).resolves.toBe(false);
  });

  it("uses the default timeout for a missing or invalid one", () => {
    expect(DEFAULT_FLUSH_TIMEOUT_MS).toBe(2000);
    expect(flushTimeout(undefined)).toBe(2000);
    expect(flushTimeout(-1)).toBe(2000);
    expect(flushTimeout(Number.NaN)).toBe(2000);
    expect(flushTimeout(Number.POSITIVE_INFINITY)).toBe(2000);
    expect(flushTimeout("100")).toBe(2000);
    expect(flushTimeout(0)).toBe(0);
    expect(flushTimeout(250)).toBe(250);
  });

  it("registers no global provider, context manager or propagator", async () => {
    const setTracerProvider = vi.spyOn(trace, "setGlobalTracerProvider");
    const setLoggerProvider = vi.spyOn(logs, "setGlobalLoggerProvider");
    const setContextManager = vi.spyOn(context, "setGlobalContextManager");
    const setPropagator = vi.spyOn(propagation, "setGlobalPropagator");
    const request = fakeRequestContext();
    installVercelReader(() => request);
    enableRequestFlush("1");

    const sdk = initSdk();
    await sdk.agent({ name: "checkout" }, async () => "done");
    await sdk.flush();
    for (const scheduled of request.scheduled) {
      await (typeof scheduled === "function" ? scheduled() : scheduled);
    }

    expect(setTracerProvider).not.toHaveBeenCalled();
    expect(setLoggerProvider).not.toHaveBeenCalled();
    expect(setContextManager).not.toHaveBeenCalled();
    expect(setPropagator).not.toHaveBeenCalled();
    vi.restoreAllMocks();
  });
});

describe("per-request flush on Vercel", () => {
  it("schedules nothing until withStruct's marker is handed over", async () => {
    const request = fakeRequestContext();
    installVercelReader(() => request);
    const sdk = initSdk();

    // struct.init() alone: no per-request work.
    await sdk.agent({ name: "checkout" }, async () => "ok");
    expect(request.scheduled).toHaveLength(0);

    // Anything but withStruct's inlined "1" (no withStruct: undefined) leaves it off.
    for (const marker of [undefined, "", "0", "true", 1, true]) enableRequestFlush(marker);
    await sdk.agent({ name: "checkout" }, async () => "ok");
    expect(request.scheduled).toHaveLength(0);

    enableRequestFlush("1");
    await sdk.agent({ name: "checkout" }, async () => "ok");
    expect(request.scheduled).toHaveLength(1);
  });

  it("skips Struct's span processor, which @vercel/otel flushes; struct.flush() includes it", async () => {
    const request = fakeRequestContext();
    installVercelReader(() => request);
    enableRequestFlush("1");
    const spanProcessor = spyComponent();
    const logProcessor = spyComponent();
    const metricReader = spyComponent();
    registerFlushable(spanProcessor, "span");
    registerFlushable(logProcessor, "log");
    registerFlushable(metricReader, "metric");

    scheduleRequestFlush();
    await (request.scheduled[0] as () => Promise<unknown>)();
    expect(spanProcessor.forceFlush).not.toHaveBeenCalled();
    expect(logProcessor.forceFlush).toHaveBeenCalledTimes(1);
    expect(metricReader.forceFlush).toHaveBeenCalledTimes(1);

    await new StructSDK().flush();
    expect(spanProcessor.forceFlush).toHaveBeenCalledTimes(1);
    expect(logProcessor.forceFlush).toHaveBeenCalledTimes(2);
    expect(metricReader.forceFlush).toHaveBeenCalledTimes(2);
    expect(spanProcessor.shutdown).not.toHaveBeenCalled();
  });

  it("schedules one flush per request, as a function Vercel runs after the response", async () => {
    const requestA = fakeRequestContext();
    const requestB = fakeRequestContext();
    let current: FakeRequestContext = requestA;
    installVercelReader(() => current);
    enableRequestFlush("1");
    const sdk = initSdk();
    const spy = spyProcessor();
    sdk.addSpanProcessor(spy);

    await sdk.agent({ name: "checkout" }, async () => {
      await sdk.tool({ name: "lookup" }, async () => "row");
    });
    await sdk.agent({ name: "checkout" }, async () => "second agent, same request");

    expect(requestA.scheduled).toHaveLength(1);
    expect(typeof requestA.scheduled[0]).toBe("function");
    expect(spy.forceFlush).not.toHaveBeenCalled(); // nothing flushes until Vercel runs it

    await (requestA.scheduled[0] as () => Promise<unknown>)();
    expect(spy.forceFlush).toHaveBeenCalledTimes(1);
    expect(receiver.paths).toContain("/v1/traces");

    current = requestB;
    await sdk.agent({ name: "checkout" }, async () => "next request");
    expect(requestB.scheduled).toHaveLength(1);
    expect(requestA.scheduled).toHaveLength(1);
  });

  it("flushes components registered inside the app's providers too", async () => {
    const request = fakeRequestContext();
    installVercelReader(() => request);
    enableRequestFlush("1");
    const logProcessor = spyComponent();
    const metricReader = spyComponent();
    registerFlushable(logProcessor, "log");
    registerFlushable(metricReader, "metric");

    scheduleRequestFlush();
    await (request.scheduled[0] as () => Promise<unknown>)();

    expect(logProcessor.forceFlush).toHaveBeenCalledTimes(1);
    expect(metricReader.forceFlush).toHaveBeenCalledTimes(1);
    expect(logProcessor.shutdown).not.toHaveBeenCalled();
  });

  it("stops waiting at the request's budget and never rejects", async () => {
    const request = fakeRequestContext();
    installVercelReader(() => request);
    enableRequestFlush("1");
    const hanging = spyComponent(never);
    registerFlushable(hanging, "log");

    scheduleRequestFlush(100);
    const started = Date.now();
    await expect((request.scheduled[0] as () => Promise<unknown>)()).resolves.toBeUndefined();
    const elapsed = Date.now() - started;

    expect(elapsed).toBeGreaterThanOrEqual(90);
    expect(elapsed).toBeLessThan(1000);
    expect(hanging.shutdown).not.toHaveBeenCalled();
  });

  it("does nothing outside Vercel, and a faulty request context never reaches the app", async () => {
    const component = spyComponent();
    registerFlushable(component, "log");
    enableRequestFlush("1"); // on, so only the missing or faulty context keeps it off

    // No reader at all: a plain Node process.
    expect(() => scheduleRequestFlush()).not.toThrow();
    const sdk = initSdk();
    await expect(sdk.agent({ name: "checkout" }, async () => "ok")).resolves.toBe("ok");

    // A reader outside a request, and readers or contexts that throw.
    const cases: Array<() => void> = [
      () => installVercelReader(() => undefined),
      () => installVercelReader(() => {
        throw new Error("get boom");
      }),
      () => installVercelReader(() => ({
        waitUntil: () => {
          throw new Error("waitUntil boom");
        },
      })),
      () => installVercelReader(() => ({ waitUntil: "not a function" })),
      () => {
        (globalThis as Record<symbol, unknown>)[VERCEL_REQUEST_CONTEXT] = { get: "not a function" };
      },
    ];
    for (const install of cases) {
      install();
      expect(() => scheduleRequestFlush()).not.toThrow();
      await expect(sdk.agent({ name: "checkout" }, async () => "ok")).resolves.toBe("ok");
    }

    expect(component.forceFlush).not.toHaveBeenCalled();
  });

  it("a log record from struct.init()'s logger schedules the flush in a request with no spans", async () => {
    enableRequestFlush("1");
    const request = fakeRequestContext();
    installVercelReader(() => request);
    const sdk = initSdk();

    sdk.getLogger("checkout").emit({ body: "order placed" });
    sdk.getLogger("checkout").emit({ body: "receipt sent" });
    expect(request.scheduled).toHaveLength(1);

    await (request.scheduled[0] as () => Promise<unknown>)();
    expect(receiver.paths).toContain("/v1/logs");
    expect(receiver.paths).not.toContain("/v1/traces");
  });

  it("schedules one callback per request across two copies of the SDK module (ESM and CommonJS)", async () => {
    enableRequestFlush("1");
    const request = fakeRequestContext();
    installVercelReader(() => request);
    const component = spyComponent();
    registerFlushable(component, "log");

    // A second copy of the module, as when one entry is `import`ed and another `require`d.
    vi.resetModules();
    const copy = await import("../src/flush.js");
    expect(copy.scheduleRequestFlush).not.toBe(scheduleRequestFlush);

    scheduleRequestFlush();
    copy.scheduleRequestFlush();
    scheduleRequestFlush();
    expect(request.scheduled).toHaveLength(1);

    await (request.scheduled[0] as () => Promise<unknown>)();
    expect(component.forceFlush).toHaveBeenCalledTimes(1);
  });
});

describe("a web server that closes, outside Vercel", () => {
  const nodeClose = Server.prototype.close;

  /** A listening server with one request running, and how to let that request finish. */
  async function serverWithRequest(): Promise<{ server: Server; finishRequest: () => void }> {
    let finishRequest = (): void => {};
    const server = new Server((_req, res) => (finishRequest = () => res.end()));
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const arrived = new Promise<void>((resolve) => server.once("request", () => resolve()));
    get({ port: (server.address() as AddressInfo).port, host: "127.0.0.1", agent: false }, (res) => res.resume());
    await arrived;
    return { server, finishRequest: () => finishRequest() };
  }

  it("sends what Struct holds as the server starts to close, and again before it reports that it has closed", async () => {
    enableRequestFlush("1");
    const sdk = initSdk();
    const component = spyComponent();
    registerFlushable(component, "log");
    const { server, finishRequest } = await serverWithRequest();
    const logger = sdk.getLogger("checkout");
    logger.emit({ body: "before the close" });

    let arrivedByClose: string[] | undefined;
    const closed = new Promise<void>((resolve) => {
      server.close(() => {
        arrivedByClose = receiver.logBodies;
        resolve();
      });
    });
    await until(() => receiver.logBodies.length === 1);
    expect(arrivedByClose).toBeUndefined();

    logger.emit({ body: "by the running request" });
    finishRequest();
    await closed;
    expect(arrivedByClose).toEqual(["before the close", "by the running request"]);
    expect(component.forceFlush).toHaveBeenCalledTimes(2);
    expect(component.shutdown).not.toHaveBeenCalled();

    // The SDK keeps running: the app may have closed only one of its servers.
    logger.emit({ body: "after the close" });
    await sdk.flush();
    expect(receiver.logBodies).toContain("after the close");
  });

  it("waits at most two seconds for Struct", async () => {
    enableRequestFlush("1");
    registerFlushable(spyComponent(never), "log");
    const { server, finishRequest } = await serverWithRequest();
    let closedAt = 0;
    server.once("close", () => (closedAt = Date.now()));
    const reported = new Promise<number>((resolve) => server.close(() => resolve(Date.now())));
    finishRequest();

    const waited = (await reported) - closedAt;
    expect(waited).toBeGreaterThanOrEqual(1_990);
    expect(waited).toBeLessThan(2_500);
  });

  it("changes nothing on Vercel or without withStruct's marker", () => {
    for (const marker of [undefined, "", "0", "true", 1, true]) enableRequestFlush(marker);
    expect(Server.prototype.close).toBe(nodeClose);

    vi.stubEnv("VERCEL", "1");
    enableRequestFlush("1");
    vi.unstubAllEnvs();
    expect(Server.prototype.close).toBe(nodeClose);
  });

  it("wraps close() once across two copies of the SDK module (ESM and CommonJS)", async () => {
    enableRequestFlush("1");
    const wrapped = Server.prototype.close;
    expect(wrapped).not.toBe(nodeClose);
    enableRequestFlush("1");
    vi.resetModules();
    const copy = await import("../src/flush.js");
    expect(copy.enableRequestFlush).not.toBe(enableRequestFlush);
    copy.enableRequestFlush("1");
    expect(Server.prototype.close).toBe(wrapped);
  });

  it("keeps close()'s own result, callback arguments and errors", async () => {
    enableRequestFlush("1");
    const { server, finishRequest } = await serverWithRequest();
    finishRequest();
    const calls: Array<{ self: unknown; args: unknown[] }> = [];
    const close = (): Promise<void> =>
      new Promise((resolve) => {
        const returned = server.close(function (this: unknown, ...args: unknown[]) {
          calls.push({ self: this, args });
          resolve();
        });
        expect(returned).toBe(server);
      });
    await close();
    await close();
    expect(calls).toEqual([
      { self: server, args: [] },
      { self: server, args: [expect.objectContaining({ code: "ERR_SERVER_NOT_RUNNING" })] },
    ]);

    // Without a callback, as before.
    const other = await serverWithRequest();
    other.finishRequest();
    const event = new Promise((resolve) => other.server.once("close", resolve));
    expect(other.server.close()).toBe(other.server);
    await event;

    // Another tool wrapped close() first, with a result of its own.
    resetFlushablesForTests();
    const result = {} as Server;
    vi.spyOn(Server.prototype, "close").mockReturnValue(result);
    enableRequestFlush("1");
    const returned = new Server().close();
    resetFlushablesForTests();
    vi.restoreAllMocks();
    expect(returned).toBe(result);
  });

  it("leaves an error the app's callback throws an uncaught exception", async () => {
    enableRequestFlush("1");
    const { server, finishRequest } = await serverWithRequest();
    finishRequest();
    const listeners = process.listeners("uncaughtException");
    process.removeAllListeners("uncaughtException");
    try {
      const boom = new Error("callback boom");
      const caught = new Promise<unknown[]>((resolve) => {
        process.once("uncaughtException", (error, origin) => resolve([error, origin]));
      });
      server.close(() => {
        throw boom;
      });
      expect(await caught).toEqual([boom, "uncaughtException"]);
    } finally {
      for (const listener of listeners) process.on("uncaughtException", listener);
    }
  });
});

describe("overlapping flushes", () => {
  /** Struct's two log processors: struct.init()'s private one and the factory's in the app's provider. */
  const setups: Array<[string, () => { emit: (body: string) => void; close: () => Promise<void> }]> = [
    [
      "struct.init()'s private logger",
      () => {
        const sdk = initSdk();
        return { emit: (body) => sdk.getLogger("checkout").emit({ body }), close: () => Promise.resolve() };
      },
    ],
    [
      "the factory's log processor",
      () => {
        const provider = new LoggerProvider({
          processors: [structLogRecordProcessor({ ingestKey: "pk-test", endpoint: receiver.url })],
        });
        return {
          emit: (body) => provider.getLogger("checkout").emit({ body }),
          close: () => provider.shutdown(),
        };
      },
    ],
  ];

  for (const [name, setup] of setups) {
    it(`a later flush exports the records emitted while an earlier one is still exporting: ${name}`, async () => {
      const logger = setup();
      const releaseA = receiver.hold("/v1/logs");

      logger.emit("A");
      const flushA = new StructSDK().flush(10_000);
      await until(() => receiver.logBodies.length === 1); // A's export is out, unanswered

      logger.emit("B");
      let bodiesWhenBDone: string[] | undefined;
      const flushB = new StructSDK().flush(10_000).then(() => {
        bodiesWhenBDone = [...receiver.logBodies];
      });
      await sleep(200);
      expect(bodiesWhenBDone).toBeUndefined(); // B waits for its own export, not just A's

      releaseA();
      await flushB;
      expect(bodiesWhenBDone).toEqual(["A", "B"]); // each once, B before B's flush finished
      await flushA;
      await logger.close();
    });
  }

  it("a flush started by the app's provider and one started by Struct share the factory processor's gate", async () => {
    const provider = new LoggerProvider({
      processors: [structLogRecordProcessor({ ingestKey: "pk-test", endpoint: receiver.url })],
    });
    const logger = provider.getLogger("checkout");
    const releaseA = receiver.hold("/v1/logs");

    logger.emit({ body: "A" });
    const hostFlush = provider.forceFlush(); // the app flushes its own provider
    await until(() => receiver.logBodies.length === 1);

    logger.emit({ body: "B" });
    let bodiesWhenStructDone: string[] | undefined;
    const structFlush = new StructSDK().flush(10_000).then(() => {
      bodiesWhenStructDone = [...receiver.logBodies];
    });
    await sleep(200);
    expect(bodiesWhenStructDone).toBeUndefined();

    releaseA();
    await structFlush;
    expect(bodiesWhenStructDone).toEqual(["A", "B"]);
    await hostFlush;
    await provider.shutdown();
  });

  it("struct.init()'s logger: shutdown during a flush still exports the records emitted during it", async () => {
    const sdk = initSdk();
    const logger = sdk.getLogger("checkout");
    const releaseA = receiver.hold("/v1/logs");

    logger.emit({ body: "A" });
    void sdk.flush(10_000);
    await until(() => receiver.logBodies.length === 1); // A's export is out, unanswered

    logger.emit({ body: "B" });
    let bodiesWhenShutDown: string[] | undefined;
    const shutdown = sdk.shutdown(10_000).then(() => {
      bodiesWhenShutDown = [...receiver.logBodies];
    });
    await sleep(200);
    expect(bodiesWhenShutDown).toBeUndefined(); // shutdown waits for the running flush

    releaseA();
    await shutdown;
    expect(bodiesWhenShutDown).toEqual(["A", "B"]); // each exactly once
  });

  it("struct.init()'s logger: a flush that gave up mid-drain doesn't let a later one return before its records export", async () => {
    // The batch processor drains 100-record batches one after another. The first caller's
    // deadline passes mid-drain; the second must still wait for the drain and export B.
    sink.delay("/v1/logs", 150);
    const sdk = initSdk();
    const logger = sdk.getLogger("checkout");
    for (let i = 0; i < 300; i += 1) logger.emit({ body: `A${i}` }); // three batches, about 450 ms

    await sdk.flush(200); // gives up mid-drain
    expect(receiver.logBodies).not.toContain("A299");

    logger.emit({ body: "B" });
    let bodiesWhenDone: string[] | undefined;
    await sdk.flush(5_000).then(() => {
      bodiesWhenDone = [...receiver.logBodies];
    });
    expect(bodiesWhenDone).toContain("A299");
    expect(bodiesWhenDone).toContain("B");
    expect(bodiesWhenDone!.filter((body) => body === "B")).toHaveLength(1);
  });

  it("a FlushGate runs one flush at a time and one shared follow-up", async () => {
    let runs = 0;
    let finishFirst: () => void = () => {};
    const gate = new FlushGate(() => {
      runs += 1;
      return runs === 1 ? new Promise<void>((resolve) => (finishFirst = resolve)) : Promise.resolve();
    });

    const first = gate.flushWithin(5_000);
    const second = gate.flushWithin(5_000);
    const third = gate.flushWithin(5_000);
    await sleep(20);
    expect(runs).toBe(1);

    finishFirst();
    await Promise.all([first, second, third]);
    expect(runs).toBe(2); // the second and third share one follow-up
    await gate.flushWithin(5_000);
    expect(runs).toBe(3); // nothing running: a new flush
  });
});

describe("a span batch already exporting", () => {
  /** The trace IDs' span names in every `/v1/traces` request, in arrival order. */
  const spanNames = (): string[] =>
    sink.to("/v1/traces").flatMap((request) => itemsOf(decodeTraces(request.body)).map((span) => String(span.name)));

  const setups: Array<[string, () => { tracer: Tracer; close: () => Promise<void> }]> = [
    [
      "struct.init()'s private tracer",
      () => {
        const sdk = initSdk();
        return { tracer: sdk.getTracer("checkout"), close: () => Promise.resolve() };
      },
    ],
    [
      "the factory's span processor",
      () => {
        const provider = new BasicTracerProvider({
          spanProcessors: [structSpanProcessor({ ingestKey: "pk-test", endpoint: receiver.url })],
        });
        return { tracer: provider.getTracer("checkout"), close: () => provider.shutdown() };
      },
    ],
  ];

  for (const [name, setup] of setups) {
    it(`struct.flush() waits for a full batch that started exporting on its own: ${name}`, async () => {
      const { tracer, close } = setup();
      const release = receiver.hold("/v1/traces");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`span-${i}`).end(); // a full batch exports at once
      await until(() => sink.to("/v1/traces").length === 1);

      let done = false;
      const flush = new StructSDK().flush(5_000).then(() => {
        done = true;
      });
      await sleep(200);
      expect(done).toBe(false); // waits for the batch on the wire

      release();
      await flush;
      const names = spanNames();
      expect(names).toHaveLength(100);
      expect(new Set(names).size).toBe(100); // each span once
      await close();
    });

    it(`struct.flush() still returns near its deadline when that export never answers: ${name}`, async () => {
      const { tracer, close } = setup();
      receiver.hold("/v1/traces");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`span-${i}`).end();
      await until(() => sink.to("/v1/traces").length === 1);

      const started = Date.now();
      await expect(new StructSDK().flush(300)).resolves.toBeUndefined();
      const elapsed = Date.now() - started;
      expect(elapsed).toBeGreaterThanOrEqual(280);
      expect(elapsed).toBeLessThan(1_000);
      void close();
    });
  }
});

describe("gates when a flush never settles", () => {
  it("a FlushGate whose flush never settles keeps one flush running and no caller once its deadline passes", async () => {
    let runs = 0;
    const gate = new FlushGate(() => {
      runs += 1;
      return never();
    });
    for (let round = 0; round < 3; round += 1) {
      const results = await Promise.all(Array.from({ length: 20 }, () => gate.flushWithin(10)));
      expect(results.every((finished) => !finished)).toBe(true);
      expect(gate.waiting()).toBe(0);
    }
    expect(runs).toBe(1);
  });
});

describe("metric readers", () => {
  it("a flush that starts while an export is out collects again: measurements recorded during it are exported", async () => {
    const reader = structMetricReader({ ingestKey: "pk-test", endpoint: receiver.url });
    const meterProvider = new MeterProvider({ readers: [reader] });
    const meter = meterProvider.getMeter("checkout");
    try {
      const releaseA = receiver.hold("/v1/metrics");
      meter.createCounter("checkout.a").add(1);
      const flushA = new StructSDK().flush(10_000);
      await until(() => sink.to("/v1/metrics").length === 1); // A collected and out, unanswered

      meter.createCounter("checkout.b").add(1);
      let namesWhenBDone: string[] | undefined;
      const flushB = new StructSDK().flush(10_000).then(() => {
        namesWhenBDone = [...receiver.metricNames];
      });
      await sleep(200);
      expect(namesWhenBDone).toBeUndefined(); // B waits for its own collection

      releaseA();
      await flushB;
      expect(namesWhenBDone).toContain("checkout.a");
      expect(namesWhenBDone).toContain("checkout.b");
      await flushA;
    } finally {
      await meterProvider.shutdown();
    }
  });
});

describe("prepareFlush", () => {
  afterEach(() => resetFlushablesForTests());

  it("runs on every component before any of them flushes", async () => {
    const order: string[] = [];
    registerFlushable({ forceFlush: async () => void order.push("logs flushed") }, "log");
    registerFlushable(
      {
        forceFlush: async () => void order.push("observations flushed"),
        prepareFlush: () => void order.push("observations prepared"),
      },
      "observations"
    );
    await flushStructComponents(1_000);
    expect(order[0]).toBe("observations prepared");
    expect(order).toContain("logs flushed");
  });
});
