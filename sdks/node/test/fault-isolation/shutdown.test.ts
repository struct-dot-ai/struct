/**
 * Shutdown-timeout fault-isolation tests — T12 (TS equivalent of Python T6).
 *
 * Verifies that `StructSDK.shutdown()`:
 *   * returns within `shutdownTimeoutMs` even if exporters hang;
 *   * never throws, even if exporters reject from `shutdown()`;
 *   * is a no-op when init never ran or failed;
 *   * unregisters its `beforeExit` hook so a second shutdown is safe;
 *   * accepts a per-call `timeoutMs` override and an init-level default.
 *
 * Mirrors `TestShutdown` in `sdks/python/tests/test_fault_isolation.py`.
 */
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  type SpanExporter,
} from "@opentelemetry/sdk-trace-base";
import {
  LoggerProvider,
  SimpleLogRecordProcessor,
  type LogRecordExporter,
} from "@opentelemetry/sdk-logs";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  StructSDK,
  firstFailureLogged,
  type InternalLogger,
} from "../../src/core.js";
import {
  HangingLogRecordExporter,
  HangingSpanExporter,
  ThrowingLogRecordExporter,
  ThrowingSpanExporter,
} from "../helpers/fault-helpers.js";

interface CapturedCall {
  level: "info" | "warn" | "debug";
  msg: string;
  args: unknown[];
}

function makeCapturingLogger(): {
  logger: InternalLogger;
  calls: CapturedCall[];
} {
  const calls: CapturedCall[] = [];
  const logger: InternalLogger = {
    info: (msg, ...args) => calls.push({ level: "info", msg, args }),
    warn: (msg, ...args) => calls.push({ level: "warn", msg, args }),
    debug: (msg, ...args) => calls.push({ level: "debug", msg, args }),
  };
  return { logger, calls };
}

function attachLogger(sdk: StructSDK, logger: InternalLogger): void {
  Object.defineProperty(sdk, "_internalLogger", {
    value: logger,
    writable: true,
    configurable: true,
  });
}

interface FaultSdkOptions {
  spanExporter?: SpanExporter;
  logExporter?: LogRecordExporter;
  shutdownTimeoutMs?: number;
}

/**
 * Build a `StructSDK` whose providers are wired directly to the supplied
 * exporters, bypassing `init()`. Tests can drive `shutdown()` against
 * fault-injection exporters without touching the real OTLP endpoint.
 *
 * Mirrors Python's `_make_sdk_with_exporters` helper. Uses
 * `Object.defineProperty` to set the private fields rather than adding
 * test-only public API.
 */
function makeSdkWithExporters(opts: FaultSdkOptions = {}): StructSDK {
  const sdk = new StructSDK();
  Object.defineProperty(sdk, "_initialized", {
    value: true,
    writable: true,
    configurable: true,
  });
  Object.defineProperty(sdk, "_shutdownTimeoutMs", {
    value: opts.shutdownTimeoutMs ?? 5000,
    writable: true,
    configurable: true,
  });
  if (opts.spanExporter) {
    // SimpleSpanProcessor delegates shutdown synchronously to the exporter,
    // so the provider's shutdown() reflects the exporter's behavior 1:1.
    const tp = new NodeTracerProvider({
      spanProcessors: [new SimpleSpanProcessor(opts.spanExporter)],
    });
    Object.defineProperty(sdk, "_tracerProvider", {
      value: tp,
      writable: true,
      configurable: true,
    });
  }
  if (opts.logExporter) {
    const lp = new LoggerProvider({
      processors: [new SimpleLogRecordProcessor({ exporter: opts.logExporter })],
    });
    Object.defineProperty(sdk, "_loggerProvider", {
      value: lp,
      writable: true,
      configurable: true,
    });
  }
  return sdk;
}

describe("StructSDK.shutdown() — bounded by shutdownTimeoutMs", () => {
  beforeEach(() => {
    firstFailureLogged.clear();
  });
  afterEach(() => {
    firstFailureLogged.clear();
  });

  it("hanging span exporter — returns within default 5s timeout", async () => {
    const hanging = new HangingSpanExporter(60000);
    const sdk = makeSdkWithExporters({ spanExporter: hanging });

    const start = performance.now();
    await sdk.shutdown();
    const elapsedMs = performance.now() - start;

    // 5s default + epsilon for scheduler jitter.
    expect(elapsedMs).toBeLessThan(6000);
  });

  it("hanging log exporter — returns within default 5s timeout", async () => {
    const hanging = new HangingLogRecordExporter(60000);
    const sdk = makeSdkWithExporters({ logExporter: hanging });

    const start = performance.now();
    await sdk.shutdown();
    const elapsedMs = performance.now() - start;

    expect(elapsedMs).toBeLessThan(6000);
  });

  it("throwing span exporter — shutdown does not throw, no WARN logged", async () => {
    const throwing = new ThrowingSpanExporter(
      new Error("export boom"),
      new Error("exporter shutdown boom")
    );
    const sdk = makeSdkWithExporters({ spanExporter: throwing });
    const { logger, calls } = makeCapturingLogger();
    attachLogger(sdk, logger);

    await expect(sdk.shutdown()).resolves.toBeUndefined();
    expect(throwing.shutdownCalls).toBeGreaterThanOrEqual(1);
    // Exporter shutdown faults are swallowed entirely — no WARN clutter.
    expect(calls.filter((c) => c.level === "warn")).toEqual([]);
  });

  it("throwing log exporter — shutdown does not throw", async () => {
    const throwing = new ThrowingLogRecordExporter(
      new Error("log export boom"),
      new Error("log shutdown boom")
    );
    const sdk = makeSdkWithExporters({ logExporter: throwing });

    await expect(sdk.shutdown()).resolves.toBeUndefined();
    expect(throwing.shutdownCalls).toBeGreaterThanOrEqual(1);
  });

  it("per-call timeout overrides the SDK default", async () => {
    const hanging = new HangingSpanExporter(60000);
    const sdk = makeSdkWithExporters({
      spanExporter: hanging,
      shutdownTimeoutMs: 10000,
    });

    const start = performance.now();
    await sdk.shutdown(1000);
    const elapsedMs = performance.now() - start;

    // 1s per-call override beats the 10s SDK default.
    expect(elapsedMs).toBeLessThan(1500);
  });

  it("init-level default is honored when shutdown() is called without args", async () => {
    const hanging = new HangingSpanExporter(60000);
    const sdk = makeSdkWithExporters({
      spanExporter: hanging,
      shutdownTimeoutMs: 1000,
    });

    const start = performance.now();
    await sdk.shutdown();
    const elapsedMs = performance.now() - start;

    expect(elapsedMs).toBeLessThan(1500);
  });

  it("shutdown when init never ran is a no-op (fresh SDK)", async () => {
    const fresh = new StructSDK();
    expect(fresh.initialized).toBe(false);
    // Default `_shutdownTimeoutMs` is set in the constructor so shutdown
    // can read it even when init() was never called.
    expect(
      (fresh as unknown as { _shutdownTimeoutMs: number })._shutdownTimeoutMs
    ).toBe(5000);

    await expect(fresh.shutdown()).resolves.toBeUndefined();
  });

  it("shutdown when init failed is a no-op", async () => {
    // Simulate init failure: SDK has no providers wired up.
    const sdk = new StructSDK();
    // Set a very short timeout in case anything tries to wait.
    Object.defineProperty(sdk, "_shutdownTimeoutMs", {
      value: 100,
      writable: true,
      configurable: true,
    });

    await expect(sdk.shutdown()).resolves.toBeUndefined();
  });

  it("idempotent under concurrent calls — both promises resolve", async () => {
    const sdk = makeSdkWithExporters({
      spanExporter: new InMemorySpanExporter(),
    });

    const [r1, r2] = await Promise.all([sdk.shutdown(), sdk.shutdown()]);
    expect(r1).toBeUndefined();
    expect(r2).toBeUndefined();
  });

  it("timeoutMs=0 returns essentially immediately", async () => {
    const hanging = new HangingSpanExporter(60000);
    const sdk = makeSdkWithExporters({
      spanExporter: hanging,
      shutdownTimeoutMs: 0,
    });

    const start = performance.now();
    await sdk.shutdown();
    const elapsedMs = performance.now() - start;

    expect(elapsedMs).toBeLessThan(100);
  });

  it("logs DEBUG when timeout fires, mentioning 'timed out'", async () => {
    const hanging = new HangingSpanExporter(60000);
    const sdk = makeSdkWithExporters({
      spanExporter: hanging,
      shutdownTimeoutMs: 100,
    });
    const { logger, calls } = makeCapturingLogger();
    attachLogger(sdk, logger);

    await sdk.shutdown();

    const debugMsgs = calls.filter((c) => c.level === "debug").map((c) => c.msg);
    expect(debugMsgs.some((m) => m.includes("timed out"))).toBe(true);
    // Timeout-on-atexit is noisy enough — never WARN.
    expect(calls.filter((c) => c.level === "warn")).toEqual([]);
  });

  it("healthy exporter completes quickly with no 'timed out' log", async () => {
    const inMem = new InMemorySpanExporter();
    const sdk = makeSdkWithExporters({ spanExporter: inMem });
    const { logger, calls } = makeCapturingLogger();
    attachLogger(sdk, logger);

    const start = performance.now();
    await sdk.shutdown();
    const elapsedMs = performance.now() - start;

    expect(elapsedMs).toBeLessThan(500);
    const allMsgs = calls.map((c) => c.msg);
    expect(allMsgs.some((m) => m.includes("timed out"))).toBe(false);
  });

  it("init() does not register a beforeExit listener (app owns shutdown)", async () => {
    const before = process.listenerCount("beforeExit");
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(sdk.initialized).toBe(true);
    expect(process.listenerCount("beforeExit")).toBe(before);

    await sdk.shutdown();
    expect(process.listenerCount("beforeExit")).toBe(before);
  });

  it("serverless pattern: await shutdown drains pending telemetry", async () => {
    // Drives the documented Lambda/Vercel pattern: spans recorded before
    // shutdown reach the exporter via the BatchSpanProcessor flush. We use a
    // BatchSpanProcessor with a long scheduled delay so a flush is the only
    // way the spans reach the exporter; and a custom exporter that records
    // every name it ever sees (the stock InMemorySpanExporter wipes its
    // buffer on shutdown, which would mask a successful flush).
    const { BatchSpanProcessor } = await import(
      "@opentelemetry/sdk-trace-base"
    );
    const { ExportResultCode } = await import("@opentelemetry/core");
    type ReadableSpan = import("@opentelemetry/sdk-trace-base").ReadableSpan;

    const exportedNames: string[] = [];
    const recordingExporter: SpanExporter = {
      export(spans: ReadableSpan[], resultCallback) {
        for (const s of spans) {
          exportedNames.push(s.name);
        }
        resultCallback({ code: ExportResultCode.SUCCESS });
      },
      async shutdown(): Promise<void> {
        // No-op — keep the recorded names available after the BSP's
        // shutdown sequence calls us here.
      },
      async forceFlush(): Promise<void> {},
    };

    const tp = new NodeTracerProvider({
      spanProcessors: [
        new BatchSpanProcessor(recordingExporter, {
          // Far longer than the test runtime — only an explicit flush will
          // export these spans.
          scheduledDelayMillis: 60000,
          maxQueueSize: 100,
          maxExportBatchSize: 100,
        }),
      ],
    });

    const sdk = new StructSDK();
    Object.defineProperty(sdk, "_initialized", {
      value: true,
      writable: true,
      configurable: true,
    });
    Object.defineProperty(sdk, "_shutdownTimeoutMs", {
      value: 5000,
      writable: true,
      configurable: true,
    });
    Object.defineProperty(sdk, "_tracerProvider", {
      value: tp,
      writable: true,
      configurable: true,
    });

    const tracer = tp.getTracer("test");
    const span = tracer.startSpan("serverless-work");
    span.end();

    // Nothing exported yet — the BSP timer is set far in the future.
    expect(exportedNames).toEqual([]);

    await sdk.shutdown();

    expect(exportedNames).toEqual(["serverless-work"]);
  });

  it("no unhandled promise rejections during shutdown with throwing exporter", async () => {
    const throwing = new ThrowingSpanExporter(
      new Error("export boom"),
      new Error("shutdown boom")
    );
    const sdk = makeSdkWithExporters({ spanExporter: throwing });

    const onRejection = vi.fn();
    process.on("unhandledRejection", onRejection);
    try {
      await sdk.shutdown();
      // Yield to the microtask queue so any deferred rejection has a chance
      // to surface to the unhandled-rejection handler.
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(onRejection).not.toHaveBeenCalled();
    } finally {
      process.off("unhandledRejection", onRejection);
    }
  });
});

describe("StructSDK.init() — accepts shutdownTimeoutMs", () => {
  beforeEach(() => {
    firstFailureLogged.clear();
  });
  afterEach(() => {
    firstFailureLogged.clear();
  });

  it("custom shutdownTimeoutMs is stored on the SDK", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      shutdownTimeoutMs: 10000,
    });
    expect(
      (sdk as unknown as { _shutdownTimeoutMs: number })._shutdownTimeoutMs
    ).toBe(10000);
  });

  it("default shutdownTimeoutMs is 5000ms when omitted", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(
      (sdk as unknown as { _shutdownTimeoutMs: number })._shutdownTimeoutMs
    ).toBe(5000);
  });
});
