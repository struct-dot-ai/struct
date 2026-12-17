/**
 * Init-failure isolation tests — fault-isolation T8.
 *
 * Verifies that `StructSDK.init()` never raises, leaves the SDK in a clean
 * disabled state on failure, and that decorator-style calls (`agent`,
 * `tool`) still let user code run.
 *
 * Mirrors `TestInitNeverRaises` and `TestDecoratorsWhenDisabled` in
 * `sdks/python/tests/test_fault_isolation.py`.
 *
 * Mocking strategy: `vi.hoisted` declares per-constructor "should throw"
 * flags BEFORE `vi.mock` runs. Each `vi.mock` factory imports the real
 * module and re-exports the original constructor wrapped in a class whose
 * constructor inspects the corresponding flag. Tests flip the flag, then
 * `import("../../src/core.js")` (a fresh dynamic import each test, so the
 * module-level `firstFailureLogged` set inside `core` doesn't bleed across
 * tests via cached module state). This mirrors Python's `monkeypatch.setattr`
 * approach without losing the static-import checks the rest of the codebase
 * relies on.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Socket } from "node:net";

const flags = vi.hoisted(() => ({
  otlpTraceShouldThrow: false,
  otlpLogShouldThrow: false,
  batchSpanShouldThrow: false,
  batchLogShouldThrow: false,
  nodeTracerShouldThrow: false,
  loggerProviderShouldThrow: false,
  resourceShouldThrow: false,
}));

vi.mock("../../src/exporters.js", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/exporters.js")>();
  return {
    ...actual,
    buildSpanExporter: (...args: Parameters<typeof actual.buildSpanExporter>) => {
      if (flags.otlpTraceShouldThrow) {
        throw new Error("test: span exporter constructor boom");
      }
      return actual.buildSpanExporter(...args);
    },
    buildLogExporter: (...args: Parameters<typeof actual.buildLogExporter>) => {
      if (flags.otlpLogShouldThrow) {
        throw new Error("test: log exporter constructor boom");
      }
      return actual.buildLogExporter(...args);
    },
  };
});

vi.mock("../../src/private-trace.cjs", async (importOriginal) => {
  const { default: binding } = await importOriginal<typeof import("../../src/private-trace.cjs")>();
  const actual = binding.loadPrivateTrace();
  class WrappedBatchSpanProcessor extends actual.BatchSpanProcessor {
    constructor(...args: ConstructorParameters<typeof actual.BatchSpanProcessor>) {
      if (flags.batchSpanShouldThrow) {
        throw new Error("test: BatchSpanProcessor constructor boom");
      }
      super(...args);
    }
  }
  class WrappedNodeTracerProvider extends actual.NodeTracerProvider {
    constructor(...args: ConstructorParameters<typeof actual.NodeTracerProvider>) {
      if (flags.nodeTracerShouldThrow) {
        throw new Error("test: NodeTracerProvider constructor boom");
      }
      super(...args);
    }
  }
  return {
    default: {
      loadPrivateTrace: () => ({
        BatchSpanProcessor: WrappedBatchSpanProcessor,
        NodeTracerProvider: WrappedNodeTracerProvider,
      }),
    },
  };
});

vi.mock("@opentelemetry/sdk-logs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@opentelemetry/sdk-logs")>();
  class WrappedBatchLogRecordProcessor extends actual.BatchLogRecordProcessor {
    constructor(
      ...args: ConstructorParameters<typeof actual.BatchLogRecordProcessor>
    ) {
      if (flags.batchLogShouldThrow) {
        throw new Error("test: BatchLogRecordProcessor constructor boom");
      }
      super(...args);
    }
  }
  class WrappedLoggerProvider extends actual.LoggerProvider {
    constructor(...args: ConstructorParameters<typeof actual.LoggerProvider>) {
      if (flags.loggerProviderShouldThrow) {
        throw new Error("test: LoggerProvider constructor boom");
      }
      super(...args);
    }
  }
  return {
    ...actual,
    BatchLogRecordProcessor: WrappedBatchLogRecordProcessor,
    LoggerProvider: WrappedLoggerProvider,
  };
});

vi.mock("@opentelemetry/resources", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@opentelemetry/resources")>();
  const wrappedResourceFromAttributes: typeof actual.resourceFromAttributes = (
    ...args
  ) => {
    if (flags.resourceShouldThrow) {
      throw new Error("test: resourceFromAttributes boom");
    }
    return actual.resourceFromAttributes(...args);
  };
  return { ...actual, resourceFromAttributes: wrappedResourceFromAttributes };
});

import { StructSDK, firstFailureLogged } from "../../src/core.js";

interface CapturedWarn {
  msg: string;
  args: unknown[];
}

function captureWarns(sdk: StructSDK): CapturedWarn[] {
  const warns: CapturedWarn[] = [];
  // Replace the SDK's internal logger so we can assert on the exact WARN
  // emitted by init(). We keep info/debug as no-ops; tests only care that
  // exactly one WARN with the expected text fires.
  Object.defineProperty(sdk, "_internalLogger", {
    value: {
      info: () => undefined,
      warn: (msg: string, ...args: unknown[]) => warns.push({ msg, args }),
      debug: () => undefined,
    },
    writable: true,
    configurable: true,
  });
  return warns;
}

function resetAllFlags(): void {
  flags.otlpTraceShouldThrow = false;
  flags.otlpLogShouldThrow = false;
  flags.batchSpanShouldThrow = false;
  flags.batchLogShouldThrow = false;
  flags.nodeTracerShouldThrow = false;
  flags.loggerProviderShouldThrow = false;
  flags.resourceShouldThrow = false;
}

function expectDisabled(sdk: StructSDK): void {
  expect(sdk.initialized).toBe(false);
  expect((sdk as unknown as { _tracerProvider: unknown })._tracerProvider).toBeUndefined();
  expect((sdk as unknown as { _loggerProvider: unknown })._loggerProvider).toBeUndefined();
}

async function expectDecoratorsPassthrough(sdk: StructSDK): Promise<void> {
  // Sync return value
  const syncResult = await sdk.agent({ name: "x" }, () => 7);
  expect(syncResult).toBe(7);

  // Async return value
  const asyncResult = await sdk.agent({ name: "y" }, async () => "ok");
  expect(asyncResult).toBe("ok");

  // Tool sync + async
  const toolSync = await sdk.tool({ name: "t" }, () => 6);
  expect(toolSync).toBe(6);
  const toolAsync = await sdk.tool({ name: "t" }, async () => 8);
  expect(toolAsync).toBe(8);

  // Errors thrown by user code still propagate (only telemetry is suppressed).
  await expect(
    sdk.agent({ name: "boom" }, () => {
      throw new Error("user-boom");
    })
  ).rejects.toThrow("user-boom");
}

describe("StructSDK.init() — never throws on construction faults", () => {
  beforeEach(() => {
    resetAllFlags();
    firstFailureLogged.clear();
  });

  afterEach(() => {
    resetAllFlags();
    firstFailureLogged.clear();
  });

  it("the span exporter throws — init returns, SDK disabled", async () => {
    flags.otlpTraceShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("the log exporter throws — init returns, SDK disabled", async () => {
    flags.otlpLogShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("BatchSpanProcessor throws — init returns, SDK disabled", async () => {
    flags.batchSpanShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("BatchLogRecordProcessor throws — init returns, SDK disabled", async () => {
    flags.batchLogShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("NodeTracerProvider throws — init returns, SDK disabled", async () => {
    flags.nodeTracerShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("LoggerProvider throws — init returns, SDK disabled", async () => {
    flags.loggerProviderShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("Resource throws — init returns, SDK disabled", async () => {
    flags.resourceShouldThrow = true;
    const sdk = new StructSDK();
    const warns = captureWarns(sdk);

    expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" })).not.toThrow();
    expectDisabled(sdk);
    await expectDecoratorsPassthrough(sdk);
    expect(warns.filter((w) => w.msg.includes("init failed"))).toHaveLength(1);
  });

  it("init() failure does NOT register a beforeExit listener", () => {
    flags.otlpTraceShouldThrow = true;
    const sdk = new StructSDK();
    captureWarns(sdk);

    const before = process.listenerCount("beforeExit");
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    const after = process.listenerCount("beforeExit");

    expect(after).toBe(before);
  });

  it("called twice is idempotent — second call logs warn, no re-init", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-first", endpoint: "http://localhost:4318" });
    const firstProvider = (sdk as unknown as { _tracerProvider: unknown })._tracerProvider;
    expect(sdk.initialized).toBe(true);

    const warns = captureWarns(sdk);
    sdk.init({ ingestKey: "pk-second", endpoint: "http://other:4318" });

    // Provider unchanged, original key unchanged.
    expect(
      (sdk as unknown as { _tracerProvider: unknown })._tracerProvider
    ).toBe(firstProvider);
    expect(sdk.ingestKey).toBe("pk-first");
    expect(warns.filter((w) => w.msg.includes("called multiple times"))).toHaveLength(1);
  });

  it("unreachable endpoint does not cause a connection during init", async () => {
    const connect = vi.spyOn(Socket.prototype, "connect").mockImplementation(() => {
      throw new Error("init attempted network I/O");
    });
    const sdk = new StructSDK();
    try {
      sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1" });
      expect(connect).not.toHaveBeenCalled();
      expect(sdk.initialized).toBe(true);
    } finally {
      connect.mockRestore();
      await sdk.shutdown();
    }
  });
});

describe("StructSDK decorators — passthrough when disabled", () => {
  beforeEach(() => {
    resetAllFlags();
    firstFailureLogged.clear();
  });

  afterEach(() => {
    resetAllFlags();
    firstFailureLogged.clear();
  });

  it("agent() / tool() pass through when init() was never called", async () => {
    const sdk = new StructSDK();
    expect(sdk.initialized).toBe(false);

    const r1 = await sdk.agent({ name: "fresh" }, () => "ran");
    const r2 = await sdk.tool({ name: "tt" }, async () => 42);
    expect(r1).toBe("ran");
    expect(r2).toBe(42);
  });

  it("agent() / tool() pass through when init() failed", async () => {
    flags.otlpTraceShouldThrow = true;
    const sdk = new StructSDK();
    captureWarns(sdk);
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(sdk.initialized).toBe(false);

    await expectDecoratorsPassthrough(sdk);
  });
});
