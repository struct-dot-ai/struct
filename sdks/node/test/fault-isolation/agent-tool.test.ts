/**
 * `agent()` and `tool()` fault-isolation tests — fault-isolation T10.
 *
 * Verifies that telemetry failures inside `sdk.agent()` and `sdk.tool()`
 * NEVER:
 *   - replace the user's `fn` return value with a telemetry exception, or
 *   - mask the user's exception during error recording, or
 *   - leak unhandled promise rejections, or
 *   - corrupt the OTel context after the call returns.
 *
 * Mirrors `TestAgentContextHardening` and `TestToolContextHardening` in
 * `sdks/python/tests/test_fault_isolation.py`.
 */
import {
  context as otelContext,
  trace,
  type Span,
  type Tracer,
} from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import {
  StructSDK,
  firstFailureLogged,
  type InternalLogger,
} from "../../src/core.js";
import { ThrowingSpan, makeThrowingTracer } from "../helpers/fault-helpers.js";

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

interface Harness {
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
  capturedCalls: CapturedCall[];
}

function buildHarness(options?: { contentCapture?: ContentCaptureMode }): Harness {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    ...options,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));

  const { logger, calls } = makeCapturingLogger();
  Object.defineProperty(sdk, "_internalLogger", {
    value: logger,
    writable: true,
    configurable: true,
  });

  return { sdk, spanExporter, capturedCalls: calls };
}

/**
 * Replace the SDK's tracer-provider so `getTracer()` returns a wrapper that
 * routes all spans through `spanFactory`. Used to inject `ThrowingSpan` for
 * fault tests without monkey-patching individual span calls.
 */
function installThrowingTracer(
  sdk: StructSDK,
  spanFactory: (real: Span) => Span
): void {
  const realProvider = (sdk as unknown as {
    _tracerProvider: { getTracer: (name: string) => Tracer };
  })._tracerProvider;
  // Capture the bound original BEFORE overriding — otherwise the wrapper
  // recurses into itself.
  const originalGetTracer = realProvider.getTracer.bind(realProvider);
  const wrappedGetTracer = (name: string): Tracer => {
    const realTracer = originalGetTracer(name);
    return makeThrowingTracer(realTracer, spanFactory);
  };
  Object.defineProperty(realProvider, "getTracer", {
    value: wrappedGetTracer,
    writable: true,
    configurable: true,
  });
}

/**
 * Replace the SDK's tracer-provider so `getTracer()` returns a tracer whose
 * `startSpan` always throws. Used to verify that `agent()` / `tool()` fall
 * through to running the user's `fn` directly.
 */
function installStartSpanThrowingTracer(sdk: StructSDK): void {
  const realProvider = (sdk as unknown as {
    _tracerProvider: { getTracer: (name: string) => Tracer };
  })._tracerProvider;
  const boomTracer: Tracer = {
    startSpan() {
      throw new Error("start span boom");
    },
    startActiveSpan: ((..._args: unknown[]) => {
      throw new Error("start span boom");
    }) as Tracer["startActiveSpan"],
  };
  Object.defineProperty(realProvider, "getTracer", {
    value: () => boomTracer,
    writable: true,
    configurable: true,
  });
}

function expectWarnFor(calls: CapturedCall[], site: string): void {
  const matching = calls.filter(
    (c) => c.level === "warn" && c.msg.includes(site)
  );
  if (matching.length === 0) {
    throw new Error(
      `expected WARN containing site '${site}', got: ${calls
        .map((c) => `${c.level}:${c.msg}`)
        .join(" | ")}`
    );
  }
}

beforeEach(() => firstFailureLogged.clear());
afterEach(() => firstFailureLogged.clear());

// ---------------------------------------------------------------------------
// agent() fault tests — telemetry must never replace the user's fn result
// ---------------------------------------------------------------------------

describe("agent() — telemetry fault isolation", () => {
  it("tracer.startSpan throws — user fn still runs and returns its real value", async () => {
    const harness = buildHarness();
    installStartSpanThrowingTracer(harness.sdk);

    let fnCalled = false;
    const result = await harness.sdk.agent({ name: "x" }, () => {
      fnCalled = true;
      return 42;
    });

    expect(fnCalled).toBe(true);
    expect(result).toBe(42);
    // No agent span — start_span failed.
    expect(harness.spanExporter.getFinishedSpans()).toHaveLength(0);
    expectWarnFor(harness.capturedCalls, "agent.start_span");
  });

  it("a throwing agentId getter — user fn still runs and the agent span ends", async () => {
    const harness = buildHarness();
    const options = {
      name: "x",
      get agentId(): string {
        throw new Error("agentId boom");
      },
    };

    let fnCalled = false;
    const result = await harness.sdk.agent(options, async () => {
      fnCalled = true;
      return "hello";
    });

    expect(fnCalled).toBe(true);
    expect(result).toBe("hello");
    expectWarnFor(harness.capturedCalls, "agent.set_attrs");
    const spans = harness.spanExporter.getFinishedSpans();
    expect(spans.map((s) => s.name)).toEqual(["invoke_agent x"]);
    expect(spans[0]!.attributes["gen_ai.operation.name"]).toBe("invoke_agent");
  });

  it("user fn throws + recordError throws — same Error instance propagates", async () => {
    const harness = buildHarness();
    // setAttribute throws — recordError sets `error.type` via setAttribute.
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    const userErr = new Error("user boom");
    let caught: unknown;
    try {
      await harness.sdk.agent({ name: "x" }, () => {
        throw userErr;
      });
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(userErr);
    expectWarnFor(harness.capturedCalls, "agent.record_error");
  });

  it("span.end throws — fn's return value still returned", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "end")
    );

    const result = await harness.sdk.agent({ name: "x" }, () => 7);
    expect(result).toBe(7);
    expectWarnFor(harness.capturedCalls, "agent.span_end");
  });

  it("no partial state leak: OTel active span unchanged after failing telemetry", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    const before = trace.getSpan(otelContext.active());
    await harness.sdk.agent({ name: "x" }, () => "ok");
    const after = trace.getSpan(otelContext.active());
    expect(after).toBe(before);
  });
});

// ---------------------------------------------------------------------------
// tool() fault tests
// ---------------------------------------------------------------------------

describe("tool() — telemetry fault isolation", () => {
  it("tracer.startSpan throws — user fn still runs and returns its real value", async () => {
    const harness = buildHarness();
    installStartSpanThrowingTracer(harness.sdk);

    let fnCalled = false;
    const result = await harness.sdk.tool({ name: "t" }, () => {
      fnCalled = true;
      return 99;
    });

    expect(fnCalled).toBe(true);
    expect(result).toBe(99);
    expect(harness.spanExporter.getFinishedSpans()).toHaveLength(0);
    expectWarnFor(harness.capturedCalls, "tool.start_span");
  });

  it("setAttribute throws — user fn still runs and returns its real value", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    let fnCalled = false;
    const result = await harness.sdk.tool({ name: "t" }, () => {
      fnCalled = true;
      return "tool-result";
    });

    expect(fnCalled).toBe(true);
    expect(result).toBe("tool-result");
    expectWarnFor(harness.capturedCalls, "tool.set_attrs");
  });

  it("set_result_attr throws (circular reference) — fn's value still returned", async () => {
    // Build a circular reference that JSON.stringify would fail on. The
    // SDK's `safeJsonStringify` falls back to `String(obj)`, which doesn't
    // throw — so the failure surfaces from the throwing span's
    // `setAttribute`, but the `safe()` net catches it and the user sees
    // their result unchanged. Using a tracer that breaks on setAttribute
    // exercises both `set_attrs` (pre-call) and `set_result_attr`
    // (post-call) — both must be silenced.
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    const obj: Record<string, unknown> = { hello: "world" };
    obj.self = obj; // circular

    const result = await harness.sdk.tool({ name: "t" }, () => obj);
    expect(result).toBe(obj);
    // pre-call set_attrs surfaces first; set_result_attr also fires with
    // a separate site — at least one of the WARN sites must reference
    // tool.set_attrs.
    expectWarnFor(harness.capturedCalls, "tool.set_attrs");
  });

  it("user fn throws + recordError throws — same Error instance propagates", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    const userErr = new Error("tool boom");
    let caught: unknown;
    try {
      await harness.sdk.tool({ name: "t" }, () => {
        throw userErr;
      });
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(userErr);
    expectWarnFor(harness.capturedCalls, "tool.record_error");
  });

  it("span.end throws — fn's return value still returned", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "end")
    );

    const result = await harness.sdk.tool({ name: "t" }, () => 5);
    expect(result).toBe(5);
    expectWarnFor(harness.capturedCalls, "tool.span_end");
  });
});

// ---------------------------------------------------------------------------
// Nested-scope tests — outer failure must not break inner scopes
// ---------------------------------------------------------------------------

describe("nested scopes under failing telemetry", () => {
  it("nested agent under failing outer agent still runs", async () => {
    const harness = buildHarness();
    installStartSpanThrowingTracer(harness.sdk);

    let innerCalled = false;
    const result = await harness.sdk.agent({ name: "outer" }, async () => {
      return await harness.sdk.agent({ name: "inner" }, () => {
        innerCalled = true;
        return "inner-result";
      });
    });

    expect(innerCalled).toBe(true);
    expect(result).toBe("inner-result");
  });

  it("tool inside failing agent runs", async () => {
    const harness = buildHarness();
    installStartSpanThrowingTracer(harness.sdk);

    let toolCalled = false;
    const result = await harness.sdk.agent({ name: "outer" }, async () => {
      return await harness.sdk.tool({ name: "t" }, () => {
        toolCalled = true;
        return "tool-result";
      });
    });

    expect(toolCalled).toBe(true);
    expect(result).toBe("tool-result");
  });
});

// ---------------------------------------------------------------------------
// Healthy-path regression — span attributes must match pre-T10 behavior
// ---------------------------------------------------------------------------

describe("agent() / tool() — healthy path", () => {
  it("agent creates span with all expected attributes", async () => {
    const harness = buildHarness();

    await harness.sdk.agent(
      {
        name: "checkout",
        sessionId: "sess-123",
        agentId: "agent-v1",
        version: "1.2.3",
        metadata: { repo: "checkout", pr: "456" },
      },
      async () => {}
    );

    const spans = harness.spanExporter.getFinishedSpans();
    const agent = spans.find((s) => s.name === "invoke_agent checkout");
    if (!agent) throw new Error("agent span not exported");

    expect(agent.attributes["gen_ai.operation.name"]).toBe("invoke_agent");
    // No chat call ran inside this agent — provider omitted, never "struct".
    expect(agent.attributes["gen_ai.provider.name"]).toBeUndefined();
    expect(agent.attributes["gen_ai.agent.name"]).toBe("checkout");
    expect(agent.attributes["gen_ai.agent.id"]).toBe("agent-v1");
    expect(agent.attributes["gen_ai.agent.version"]).toBe("1.2.3");
    expect(agent.attributes["gen_ai.conversation.id"]).toBe("sess-123");
    expect(agent.attributes["struct.metadata.repo"]).toBe("checkout");
    expect(agent.attributes["struct.metadata.pr"]).toBe("456");
    expect(agent.status.code).toBe(1); // OK
    expect(
      harness.capturedCalls.filter((c) => c.level === "warn")
    ).toHaveLength(0);
  });

  it("tool creates span with all expected attributes (including result)", async () => {
    const harness = buildHarness({ contentCapture: ContentCaptureMode.EventOnly });

    await harness.sdk.tool(
      { name: "search", toolCallId: "call-789" },
      async () => ["hit-1", "hit-2"]
    );

    const tool = harness.spanExporter
      .getFinishedSpans()
      .find((s) => s.name === "execute_tool search");
    if (!tool) throw new Error("tool span not exported");

    expect(tool.attributes["gen_ai.operation.name"]).toBe("execute_tool");
    // The spec's execute_tool span defines no gen_ai.provider.name.
    expect(tool.attributes["gen_ai.provider.name"]).toBeUndefined();
    expect(tool.attributes["gen_ai.tool.name"]).toBe("search");
    expect(tool.attributes["gen_ai.tool.call.id"]).toBe("call-789");
    expect(tool.attributes["gen_ai.tool.call.result"]).toBe(
      JSON.stringify(["hit-1", "hit-2"])
    );
    expect(tool.status.code).toBe(1); // OK
    expect(
      harness.capturedCalls.filter((c) => c.level === "warn")
    ).toHaveLength(0);
  });
});

// ---------------------------------------------------------------------------
// TS-specific: no unhandled promise rejections under failing telemetry
// ---------------------------------------------------------------------------

describe("agent() / tool() — promise rejection hygiene", () => {
  it("does not produce unhandled rejections under failing telemetry", async () => {
    const harness = buildHarness();
    installThrowingTracer(
      harness.sdk,
      (real) => new ThrowingSpan(real, "setAttribute")
    );

    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on("unhandledRejection", onUnhandled);

    try {
      const userErr = new Error("user boom");
      for (let i = 0; i < 5; i++) {
        const okResult = await harness.sdk.agent({ name: "x" }, () => 42);
        expect(okResult).toBe(42);

        const toolResult = await harness.sdk.tool({ name: "t" }, () => "ok");
        expect(toolResult).toBe("ok");

        let caught: unknown;
        try {
          await harness.sdk.agent({ name: "x" }, () => {
            throw userErr;
          });
        } catch (e) {
          caught = e;
        }
        expect(caught).toBe(userErr);

        try {
          await harness.sdk.tool({ name: "t" }, () => {
            throw userErr;
          });
        } catch (e) {
          caught = e;
        }
        expect(caught).toBe(userErr);
      }
      // Let any pending unhandledRejection events fire.
      await new Promise<void>((resolve) => setImmediate(resolve));
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }

    expect(unhandled).toEqual([]);
  });
});
