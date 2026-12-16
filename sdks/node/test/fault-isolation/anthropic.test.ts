/**
 * Anthropic wrapper fault-isolation tests — fault-isolation T9.
 *
 * Verifies that telemetry failures inside `wrapCreate` and `wrapStream`
 * NEVER:
 *   - replace the user's response with a telemetry exception, or
 *   - mask the user's API exception during error recording, or
 *   - leak unhandled promise rejections.
 *
 * Mirrors `TestAnthropicCreatePreCall`, `TestAnthropicCreatePostCall`,
 * `TestAnthropicCreateUserError`, `TestAnthropicCreateHealthyPath`,
 * `TestAnthropicStreamPreCall`, `TestAnthropicStreamUserError`,
 * `TestAnthropicStreamHealthyPath` in
 * `sdks/python/tests/test_fault_isolation.py`.
 *
 * The tests drive the wrappers via the test-only exports
 * `_wrapCreateForTest`, `_wrapStreamForTest`, and
 * `_setActivePatchCtxForTest`. This mirrors the Python tests' direct call
 * to `_wrap_create(original, tracer, sdk, otel_logger, is_async)` and
 * keeps the assertions focused on the wrapper's contract — not the patch
 * machinery, which has its own coverage.
 */
import { type Tracer } from "@opentelemetry/api";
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
import {
  _PatchContextForTest,
  _setActivePatchCtxForTest,
  _wrapCreateForTest,
  _wrapStreamForTest,
} from "../../src/integrations/anthropic.js";
import { ThrowingSpan, makeThrowingTracer } from "../helpers/fault-helpers.js";
import {
  MockAnthropicClient,
  MockAnthropicResponse,
  MockAnthropicStream,
} from "../helpers/mock-anthropic.js";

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
  tracer: Tracer;
  capturedCalls: CapturedCall[];
  patchCtx: _PatchContextForTest;
}

function buildHarness(
  options: {
    contentCapture?: ContentCaptureMode;
    tracer?: Tracer;
  } = {}
): Harness {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    contentCapture: options.contentCapture,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));

  const { logger, calls } = makeCapturingLogger();
  // Replace the SDK's internal logger so we can assert on the WARN/DEBUG
  // counts emitted by `safe()` calls inside the wrapper.
  Object.defineProperty(sdk, "_internalLogger", {
    value: logger,
    writable: true,
    configurable: true,
  });

  const realTracer = sdk.getTracer("struct-sdk-anthropic");
  const tracer = options.tracer ?? realTracer;
  const otelLogger = sdk.emitEvents
    ? sdk.getLogger("struct-sdk-anthropic")
    : undefined;

  const patchCtx: _PatchContextForTest = {
    tracer,
    sdk,
    logger: otelLogger,
  };
  _setActivePatchCtxForTest(patchCtx);

  return { sdk, spanExporter, tracer, capturedCalls: calls, patchCtx };
}

function clearHarness(): void {
  _setActivePatchCtxForTest(undefined);
  firstFailureLogged.clear();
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

// ---------------------------------------------------------------------------
// Pre-call telemetry tests — failures must not block the user's API call
// ---------------------------------------------------------------------------

describe("wrapCreate — pre-call telemetry isolation", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("set_request_attrs throws — user call still returns the configured response", async () => {
    // Throwing span: every set_attribute on this span raises.
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const expected = new MockAnthropicResponse();
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call(new MockAnthropicClient().messages, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
    expectWarnFor(harness.capturedCalls, "anthropic.create.set_request_attrs");
  });

  it("emit_message_events throws — user call still succeeds", async () => {
    const harness = buildHarness({
      contentCapture: ContentCaptureMode.EventOnly,
    });
    // Replace the logger.emit (used by emitAnthropicMessageEvents) with a
    // throwing version. The wrapper's safe() should swallow it.
    const otelLogger = harness.patchCtx.logger;
    if (otelLogger) {
      Object.defineProperty(otelLogger, "emit", {
        value: () => {
          throw new Error("emit boom");
        },
        configurable: true,
        writable: true,
      });
    }

    const expected = new MockAnthropicResponse();
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
    expectWarnFor(harness.capturedCalls, "anthropic.create.set_request_attrs");
  });

  it("propagate_user_prompt throws — user call still succeeds", async () => {
    // `propagateUserPromptToParent` walks the parent agent span and calls
    // `setAttribute(GEN_AI.INPUT_MESSAGES, ...)`. The helper has its own
    // inner try/catch, but the broader `setChatRequestAttrs` is wrapped in
    // safe(). To prove the broader safe() net catches a hypothetical
    // unhandled raise here, we use a throwing span: every setAttribute
    // raises (matching the failure mode of a misbehaving custom tracer).
    // The test is satisfied even if propagateUserPromptToParent's inner
    // try/catch handles its own raise — the contract is that the user's
    // call returns the mock response unchanged regardless.
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const expected = new MockAnthropicResponse();
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
  });

  it("to_input_messages throws (span_content mode) — user call still succeeds", async () => {
    // Use SpanOnly so toInputMessages is invoked. The tracer's setAttribute
    // for `gen_ai.input.messages` triggers that path; we make set_attribute
    // throw to surface the failure.
    const harness = buildHarness({
      contentCapture: ContentCaptureMode.SpanOnly,
    });
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const expected = new MockAnthropicResponse();
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
    expectWarnFor(harness.capturedCalls, "anthropic.create.set_request_attrs");
  });

  it("tracer.startSpan throws — wrapper falls through to original", async () => {
    const harness = buildHarness();
    const boomTracer: Tracer = {
      startSpan() {
        throw new Error("start span boom");
      },
      startActiveSpan: ((..._args: unknown[]) => {
        throw new Error("start span boom");
      }) as Tracer["startActiveSpan"],
    };
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: boomTracer });

    const expected = new MockAnthropicResponse();
    let originalCalled = false;
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      originalCalled = true;
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
    expect(originalCalled).toBe(true);
    // No chat span was emitted — startSpan failed.
    expect(
      harness.spanExporter.getFinishedSpans().filter((s) => s.name.startsWith("chat "))
    ).toHaveLength(0);
    expectWarnFor(harness.capturedCalls, "anthropic.create.start_span");
  });
});

// ---------------------------------------------------------------------------
// Post-call telemetry tests — must NEVER replace the user's result
// ---------------------------------------------------------------------------

describe("wrapCreate — post-call telemetry isolation", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  // HEADLINE TEST: the bug this T9 hardening fixes.
  it("post-call telemetry exception does NOT replace user result", async () => {
    const harness = buildHarness();

    // Build a response whose `usage` getter throws — drives the bug. The
    // wrapper's setChatResponseAttrs reads `response.usage` and would
    // re-raise into the user's promise without safe().
    const expected = Object.create(MockAnthropicResponse.prototype) as MockAnthropicResponse;
    expected.id = "msg_boomy";
    expected.model = "claude-3-5-sonnet";
    expected.stop_reason = "end_turn";
    expected.content = [];
    Object.defineProperty(expected, "usage", {
      get() {
        throw new Error("usage boom");
      },
    });

    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    // Object identity — the user must get back EXACTLY what Anthropic
    // returned, byte for byte.
    expect(result).toBe(expected);
    expectWarnFor(harness.capturedCalls, "anthropic.create.set_response_attrs");
  });

  it("set_response_attrs throws (throwing span) — user response still returned", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const expected = new MockAnthropicResponse();
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
  });

  it("record_pending_tool_calls throws — does not propagate", async () => {
    // recordPendingToolCalls walks `response.content`. Returning a content
    // array with an exotic block (a getter that throws) drives the failure
    // inside iterToolUses. The wrapper's safe() must swallow it.
    const harness = buildHarness();

    const boomBlock = {} as Record<string, unknown>;
    Object.defineProperty(boomBlock, "type", {
      get() {
        throw new Error("block type boom");
      },
    });
    const expected = new MockAnthropicResponse({ content: [boomBlock] });

    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
    expectWarnFor(harness.capturedCalls, "anthropic.create.set_response_attrs");
  });

  it("to_output_messages throws (span_content mode) — does not propagate", async () => {
    // span content mode invokes toOutputMessages; ensure a thrown error
    // mid-output-message construction doesn't leak.
    const harness = buildHarness({
      contentCapture: ContentCaptureMode.SpanOnly,
    });

    // A content block with a throwing `text` getter — toOutputMessages
    // reads `block.text`.
    const boomBlock = { type: "text" } as Record<string, unknown>;
    Object.defineProperty(boomBlock, "text", {
      get() {
        throw new Error("text getter boom");
      },
    });

    const expected = new MockAnthropicResponse({ content: [boomBlock] });

    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(result).toBe(expected);
  });
});

// ---------------------------------------------------------------------------
// User-error propagation — user's API exception must always reach the caller
// ---------------------------------------------------------------------------

describe("wrapCreate — user error propagation", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("user API error propagates with same Error instance (rejected promise)", async () => {
    // Anthropic's HTTP errors surface as rejected promises in TS. The
    // wrapper's promise.then(_, err => throw err) must propagate the SAME
    // error instance untouched.
    buildHarness();
    const apiErr = new Error("api dead");
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return Promise.reject(apiErr);
    });

    let caught: unknown;
    try {
      await Promise.resolve(
        wrapped.call({}, {
          model: "claude-3-5-sonnet",
          messages: [{ role: "user", content: "hi" }],
        })
      );
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(apiErr);
  });

  it("user API error when recordErrorOnSpan also throws — user error still propagates", async () => {
    // Async-rejection variant exercises the .then(_, err) error path, where
    // recordErrorOnSpan runs. With setAttribute set to throw on the
    // throwing span, the safe() around recordErrorOnSpan must swallow it
    // and the user's apiErr must still reject the outer promise.
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const apiErr = new Error("api dead");
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return Promise.reject(apiErr);
    });

    let caught: unknown;
    try {
      await Promise.resolve(
        wrapped.call({}, {
          model: "claude-3-5-sonnet",
          messages: [{ role: "user", content: "hi" }],
        })
      );
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(apiErr);
    expectWarnFor(harness.capturedCalls, "anthropic.create.record_error");
  });

  it("user API error when span.end also throws — user error still propagates", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "end")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const apiErr = new Error("api dead");
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return Promise.reject(apiErr);
    });

    let caught: unknown;
    try {
      await Promise.resolve(
        wrapped.call({}, {
          model: "claude-3-5-sonnet",
          messages: [{ role: "user", content: "hi" }],
        })
      );
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(apiErr);
    expectWarnFor(harness.capturedCalls, "anthropic.create.span_end_on_error");
  });
});

// ---------------------------------------------------------------------------
// Stream wrapper tests
// ---------------------------------------------------------------------------

describe("wrapStream — pre-call and finalize isolation", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("pre-call set_request_attrs throws — wrapper still returns the stream", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const stream = new MockAnthropicStream();
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      return stream;
    });

    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    });

    expect(result).toBe(stream);
    expectWarnFor(harness.capturedCalls, "anthropic.stream.set_request_attrs");
  });

  it("finalize set_response_attrs throws — stream completes normally for user", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const finalMsg = new MockAnthropicResponse();
    const stream = new MockAnthropicStream({ finalMessage: finalMsg });
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      return stream;
    });

    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    });

    expect(result).toBe(stream);

    // User iterates — should not throw even though setAttribute fails.
    const events: unknown[] = [];
    for await (const event of stream as MockAnthropicStream) {
      events.push(event);
    }
    expect(events).toEqual([]);

    // Trigger finalize. Must not throw.
    expect(() => stream.emitFinal()).not.toThrow();
    expectWarnFor(harness.capturedCalls, "anthropic.stream");
  });

  it("finalize record_error throws — does not propagate, user gets original error from server", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const stream = new MockAnthropicStream();
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      return stream;
    });

    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    });
    expect(result).toBe(stream);

    const serverErr = new Error("server stream error");
    // Emitting an error to the stream's listener triggers finalize(undef, err).
    // Even with setAttribute throwing in recordErrorOnSpan, the listener
    // call must not raise.
    expect(() => stream.emitError(serverErr)).not.toThrow();
    expectWarnFor(harness.capturedCalls, "anthropic.stream.record_error");
  });

  it("user iteration error propagates from the stream", async () => {
    buildHarness();
    const stream = new MockAnthropicStream();
    // Override async iterator to throw.
    const userErr = new Error("user iter boom");
    (stream as unknown as { [Symbol.asyncIterator]: () => AsyncIterator<unknown> })[
      Symbol.asyncIterator
    ] = () => {
      return {
        next: async () => {
          throw userErr;
        },
      };
    };

    const wrapped = _wrapStreamForTest(function (this: unknown) {
      return stream;
    });
    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    }) as MockAnthropicStream;

    let caught: unknown;
    try {
      for await (const _ of result) {
        void _;
      }
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(userErr);
  });

  it("tracer.startSpan throws — wrapper falls through to original (returns the stream)", async () => {
    const harness = buildHarness();
    const boomTracer: Tracer = {
      startSpan() {
        throw new Error("start span boom");
      },
      startActiveSpan: ((..._args: unknown[]) => {
        throw new Error("start span boom");
      }) as Tracer["startActiveSpan"],
    };
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: boomTracer });

    const stream = new MockAnthropicStream();
    let originalCalled = false;
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      originalCalled = true;
      return stream;
    });

    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    });

    // Original was called, the manager itself is returned, and no chat
    // span was emitted because span creation failed. The wrapper does not
    // attach event listeners on the fall-through branch.
    expect(result).toBe(stream);
    expect(originalCalled).toBe(true);
    expect(
      harness.spanExporter.getFinishedSpans().filter((s) => s.name.startsWith("chat "))
    ).toHaveLength(0);
    expectWarnFor(harness.capturedCalls, "anthropic.stream.start_span");
  });
});

// ---------------------------------------------------------------------------
// User-error propagation for stream
// ---------------------------------------------------------------------------

describe("wrapStream — user error propagation", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("user stream-call error propagates with same Error instance", () => {
    buildHarness();
    const apiErr = new Error("api dead");
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      throw apiErr;
    });

    let caught: unknown;
    try {
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        messages: [{ role: "user", content: "hi" }],
      });
    } catch (err) {
      caught = err;
    }
    expect(caught).toBe(apiErr);
  });
});

// ---------------------------------------------------------------------------
// Healthy-path tests — wrapper output identical when telemetry is healthy
// ---------------------------------------------------------------------------

describe("wrapCreate — healthy path", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("attaches all expected span attributes after T9 hardening", async () => {
    const harness = buildHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });

    const expected = new MockAnthropicResponse({
      id: "msg_abc",
      stopReason: "end_turn",
      content: [],
      usage: { input_tokens: 11, output_tokens: 22 },
    });
    const wrapped = _wrapCreateForTest(function (this: unknown) {
      return expected;
    });

    const result = await Promise.resolve(
      wrapped.call({}, {
        model: "claude-3-5-sonnet",
        max_tokens: 100,
        messages: [{ role: "user", content: "hi" }],
      })
    );
    expect(result).toBe(expected);

    const chat = harness.spanExporter
      .getFinishedSpans()
      .find((s) => s.name === "chat claude-3-5-sonnet");
    if (!chat) throw new Error("chat span not exported");
    expect(chat.attributes["gen_ai.operation.name"]).toBe("chat");
    expect(chat.attributes["gen_ai.provider.name"]).toBe("anthropic");
    expect(chat.attributes["gen_ai.request.model"]).toBe("claude-3-5-sonnet");
    expect(chat.attributes["gen_ai.request.max_tokens"]).toBe(100);
    expect(chat.attributes["gen_ai.usage.input_tokens"]).toBe(11);
    expect(chat.attributes["gen_ai.usage.output_tokens"]).toBe(22);
    expect(chat.attributes["gen_ai.response.id"]).toBe("msg_abc");
    expect(chat.status.code).toBe(1); // SpanStatusCode.OK = 1
    // No safe()-suppressed warns in the healthy path.
    expect(
      harness.capturedCalls.filter((c) => c.level === "warn")
    ).toHaveLength(0);
  });
});

describe("wrapStream — healthy path", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("creates a chat span and finalizes it on finalMessage", () => {
    const harness = buildHarness();
    const stream = new MockAnthropicStream({
      finalMessage: new MockAnthropicResponse(),
    });

    let originalCalled = false;
    const wrapped = _wrapStreamForTest(function (this: unknown) {
      originalCalled = true;
      return stream;
    });

    const result = wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    });

    expect(result).toBe(stream);
    expect(originalCalled).toBe(true);

    // Drive finalMessage to end the span; healthy path produces no WARN.
    stream.emitFinal();
    expect(
      harness.capturedCalls.filter((c) => c.level === "warn")
    ).toHaveLength(0);

    const chat = harness.spanExporter
      .getFinishedSpans()
      .find((s) => s.name === "chat claude-3-5-sonnet");
    if (!chat) throw new Error("chat span not exported");
    expect(chat.status.code).toBe(1); // OK
    expect(chat.attributes["gen_ai.operation.name"]).toBe("chat");
    expect(chat.attributes["gen_ai.request.model"]).toBe("claude-3-5-sonnet");
  });
});

// ---------------------------------------------------------------------------
// TS-specific: no unhandled promise rejections under failing telemetry
// ---------------------------------------------------------------------------

describe("wrapCreate — promise rejection hygiene", () => {
  beforeEach(() => clearHarness());
  afterEach(() => clearHarness());

  it("does not produce unhandled rejections when telemetry fails repeatedly", async () => {
    const harness = buildHarness();
    const throwingTracer = makeThrowingTracer(
      harness.tracer,
      (real) => new ThrowingSpan(real, "setAttribute")
    );
    _setActivePatchCtxForTest({ ...harness.patchCtx, tracer: throwingTracer });

    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on("unhandledRejection", onUnhandled);

    try {
      const expected = new MockAnthropicResponse();
      const wrappedOk = _wrapCreateForTest(function (this: unknown) {
        return expected;
      });

      // Async-original variant: returning a rejected promise mirrors how
      // the real Anthropic SDK reports HTTP errors. The wrapper must not
      // produce an unhandled rejection — every promise it constructs is
      // either awaited by user code or by its own internal then/catch.
      const apiErr = new Error("api dead");
      const wrappedErr = _wrapCreateForTest(function (this: unknown) {
        return Promise.reject(apiErr);
      });

      // Mix of success and async-error invocations under a throwing tracer.
      // Every error promise is awaited via try/catch so the user-side is
      // handled. The SDK side must not produce stray unhandled rejections
      // (for example, by creating a then() chain whose error branch isn't
      // attached to a parent).
      for (let i = 0; i < 5; i++) {
        const okResult = await Promise.resolve(
          wrappedOk.call({}, {
            model: "claude-3-5-sonnet",
            messages: [{ role: "user", content: "hi" }],
          })
        );
        expect(okResult).toBe(expected);

        let caughtErr: unknown;
        try {
          await Promise.resolve(
            wrappedErr.call({}, {
              model: "claude-3-5-sonnet",
              messages: [{ role: "user", content: "hi" }],
            })
          );
        } catch (e) {
          caughtErr = e;
        }
        expect(caughtErr).toBe(apiErr);
      }

      // Give any pending unhandledRejection events a microtask cycle to fire.
      await new Promise<void>((resolve) => setImmediate(resolve));
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }

    expect(unhandled).toEqual([]);
  });
});
