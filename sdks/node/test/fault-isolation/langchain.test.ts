/**
 * LangChain `StructCallbackHandler` fault-isolation tests — fault-isolation T11.
 *
 * Verifies that telemetry failures inside the LangChain callback handler
 * NEVER:
 *   - propagate to LangChain (callback methods always return without
 *     throwing — `raiseError = false` is the contract LangChain reads to
 *     decide whether to abort the user's run on a callback error),
 *   - leak unended spans (every started span is `end()`-ed even when an
 *     intermediate setStatus / record-error / setAttribute call faults), or
 *   - desync the internal `_runs` map (every successful start insert is
 *     popped on the matching end / error callback).
 *
 * Mirrors `TestLangchainOnChainStartFaults`, `TestLangchainOnChainEndFaults`,
 * `TestLangchainOnChainErrorFaults`, `TestLangchainOnChatModelStartFaults`,
 * `TestLangchainOnLLMStartFaults`, `TestLangchainOnLLMEndFaults`,
 * `TestLangchainOnLLMErrorFaults`, `TestLangchainOnToolFaults`,
 * `TestLangchainOnRetrieverFaults`, `TestLangchainStateConsistency`, and
 * `TestLangchainHealthyPath` in
 * `sdks/python/tests/test_fault_isolation.py`.
 */
import { randomUUID } from "node:crypto";

import { type Span, type Tracer } from "@opentelemetry/api";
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
import { patchCallbacksCopy } from "../../src/integrations/langchain.js";
import { StructCallbackHandler } from "../../src/integrations/langchain-callback.js";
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
  /** Tracer the handler will use — may be wrapped to inject faults. */
  tracer: Tracer;
}

function buildSdk(): {
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
  capturedCalls: CapturedCall[];
} {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-langchain",
    endpoint: "http://localhost:4318",
    contentCapture: ContentCaptureMode.SpanAndEvent,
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

function buildHandler(
  options: { spanFactory?: (real: Span) => Span; boomTracer?: boolean } = {}
): { handler: StructCallbackHandler; harness: Harness } {
  const { sdk, spanExporter, capturedCalls } = buildSdk();
  const realTracer = sdk.getTracer("struct-sdk-langchain");
  let tracer: Tracer = realTracer;
  if (options.boomTracer) {
    tracer = {
      startSpan(): Span {
        throw new Error("start span boom");
      },
      startActiveSpan: ((..._args: unknown[]) => {
        throw new Error("start span boom");
      }) as Tracer["startActiveSpan"],
    };
  } else if (options.spanFactory) {
    tracer = makeThrowingTracer(realTracer, options.spanFactory);
  }
  const otelLogger = sdk.emitEvents
    ? sdk.getLogger("struct-sdk-langchain")
    : undefined;
  const handler = new StructCallbackHandler(sdk, tracer, otelLogger);
  return {
    handler,
    harness: { sdk, spanExporter, capturedCalls, tracer },
  };
}

function expectWarn(calls: CapturedCall[]): void {
  const warns = calls.filter((c) => c.level === "warn");
  if (warns.length === 0) {
    throw new Error(
      `expected at least one WARN, got: ${calls
        .map((c) => `${c.level}:${c.msg}`)
        .join(" | ")}`
    );
  }
}

// ─── Test fixtures (LangChain-shape inputs) ──────────────────────────────────

function serialized(className: string): {
  lc: number;
  type: string;
  id: string[];
} {
  return { lc: 1, type: "constructor", id: ["langchain", "core", className] };
}

function makeMessage(role: string, content: string = ""): unknown {
  // Plain dict shape — the integration's role/parts extractor accepts dicts
  // with a `role` field.
  return { role, content };
}

function makeAIMessage(
  content: string,
  options: {
    toolCalls?: Array<{ name: string; id: string; args: Record<string, unknown> }>;
    finishReason?: string;
    usage?: { input_tokens?: number; output_tokens?: number };
  } = {}
): {
  content: string;
  tool_calls?: Array<{ name: string; id: string; args: Record<string, unknown> }>;
  response_metadata?: Record<string, unknown>;
  usage_metadata?: Record<string, unknown>;
} {
  const m: {
    content: string;
    tool_calls?: Array<{
      name: string;
      id: string;
      args: Record<string, unknown>;
    }>;
    response_metadata?: Record<string, unknown>;
    usage_metadata?: Record<string, unknown>;
  } = { content };
  if (options.toolCalls) m.tool_calls = options.toolCalls;
  if (options.finishReason) {
    m.response_metadata = { finish_reason: options.finishReason };
  }
  if (options.usage) m.usage_metadata = options.usage;
  return m;
}

function llmResult(message: unknown): {
  generations: Array<Array<{ message: unknown; text: string }>>;
} {
  return {
    generations: [
      [
        {
          message,
          text:
            (message as { content?: unknown }).content !== undefined
              ? String((message as { content?: unknown }).content)
              : "",
        },
      ],
    ],
  };
}

function startChain(handler: StructCallbackHandler, name: string = "Orchestrator"): string {
  const runId = randomUUID();
  handler.handleChainStart(
    serialized("CompiledStateGraph"),
    { messages: [] },
    runId,
    undefined,
    undefined,
    undefined,
    undefined,
    name
  );
  return runId;
}

function startChat(handler: StructCallbackHandler): string {
  const runId = randomUUID();
  handler.handleChatModelStart(
    serialized("ChatOpenAI"),
    [[makeMessage("user", "hi")]],
    runId,
    undefined,
    { invocation_params: { model: "gpt-4o", temperature: 0.7 } }
  );
  return runId;
}

function startTool(handler: StructCallbackHandler): string {
  const runId = randomUUID();
  handler.handleToolStart(
    serialized("search"),
    "query=hi",
    runId,
    undefined,
    undefined,
    undefined,
    "search"
  );
  return runId;
}

function startRetriever(handler: StructCallbackHandler): string {
  const runId = randomUUID();
  handler.handleRetrieverStart(
    serialized("Chroma"),
    "what is x?",
    runId,
    undefined,
    undefined,
    undefined,
    "vector-search"
  );
  return runId;
}

/**
 * Read the run-state map without exposing it on the public class. Tests need
 * to verify the bookkeeping invariant (every start insert is popped) without
 * leaking the field as a public API.
 */
function getRuns(handler: StructCallbackHandler): Map<string, unknown> {
  return (handler as unknown as { runs: Map<string, unknown> }).runs;
}

beforeEach(() => firstFailureLogged.clear());
afterEach(() => firstFailureLogged.clear());

// ─── handleChainStart ────────────────────────────────────────────────────────

describe("handleChainStart — telemetry fault isolation", () => {
  it("test_handleChainStart_create_span_throws_does_not_propagate", () => {
    const { handler } = buildHandler({ boomTracer: true });

    const runId = randomUUID();
    // Must not throw.
    handler.handleChainStart(
      serialized("CompiledStateGraph"),
      { messages: [] },
      runId,
      undefined,
      undefined,
      undefined,
      undefined,
      "Orchestrator"
    );

    // No leaked run state — span creation failed, run-state was NOT inserted
    // (option 2: end/error callbacks already handle missing run-state, since
    // `_runs.get(...)` returns undefined for unknown ids).
    expect(getRuns(handler).has(runId)).toBe(false);

    // End callback for the same run_id must not throw.
    handler.handleChainEnd({}, runId);
  });

  it("test_handleChainStart_set_attribute_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = randomUUID();
    handler.handleChainStart(
      serialized("CompiledStateGraph"),
      { messages: [] },
      runId,
      undefined,
      undefined,
      undefined,
      undefined,
      "Orchestrator"
    );

    // The span was created; setAttribute failed inside `safe()`. Run state
    // is recorded so the matching end callback can clean up.
    expect(getRuns(handler).has(runId)).toBe(true);
    handler.handleChainEnd({}, runId);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleChainStart_helper_throws_does_not_propagate", () => {
    // The set-attrs block also reads the active session id and inputs
    // messages; we exercise the broader set_attrs site by breaking
    // setAttribute on the chain span.
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = randomUUID();
    handler.handleChainStart(
      serialized("CompiledStateGraph"),
      { messages: [makeMessage("user", "hello")] },
      runId,
      undefined,
      undefined,
      { thread_id: "session-1" },
      "agent",
      undefined
    );

    // Run state present so end can pop.
    expect(getRuns(handler).has(runId)).toBe(true);
    handler.handleChainEnd({}, runId);
    expectWarn(harness.capturedCalls);
  });
});

// ─── handleChainEnd ──────────────────────────────────────────────────────────

describe("handleChainEnd — telemetry fault isolation", () => {
  it("test_handleChainEnd_set_status_throws_no_leaked_span", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setStatus"),
    });

    const runId = startChain(handler);
    handler.handleChainEnd({}, runId);

    const agentSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("invoke_agent "));
    expect(agentSpans).toHaveLength(1);
    // Run state cleaned up.
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleChainEnd_span_end_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "end"),
    });

    const runId = startChain(handler);
    // Must not throw.
    handler.handleChainEnd({}, runId);

    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleChainEnd_record_pending_tool_calls_throws_span_still_ended", () => {
    // handleChainEnd doesn't push pending tool calls — the equivalent
    // "auxiliary helper raises" probe is breaking setAttribute. The span
    // still ends and is exported.
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = startChain(handler);
    handler.handleChainEnd({}, runId);

    const agentSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("invoke_agent "));
    expect(agentSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
  });
});

// ─── handleChainError ────────────────────────────────────────────────────────

describe("handleChainError — telemetry fault isolation", () => {
  it("test_handleChainError_record_error_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "recordException"),
    });

    const runId = startChain(handler);
    handler.handleChainError(new Error("oops"), runId);

    const agentSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("invoke_agent "));
    expect(agentSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleChainError_set_status_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setStatus"),
    });

    const runId = startChain(handler);
    handler.handleChainError(new Error("boom"), runId);

    const agentSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("invoke_agent "));
    expect(agentSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });
});

// ─── handleChatModelStart / handleLLMEnd / handleLLMError ────────────────────

describe("Chat model / LLM — telemetry fault isolation", () => {
  it("test_handleChatModelStart_set_attribute_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = randomUUID();
    handler.handleChatModelStart(
      serialized("ChatOpenAI"),
      [[makeMessage("user", "hi")]],
      runId,
      undefined,
      { invocation_params: { model: "gpt-4o", temperature: 0.7 } }
    );

    expect(getRuns(handler).has(runId)).toBe(true);
    // End must not throw.
    handler.handleLLMEnd(llmResult(makeAIMessage("ok")), runId);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleLLMEnd_set_response_attrs_throws_span_still_ended", () => {
    // LLM-end calls setLlmResponseAttrs (which calls many setAttribute);
    // breaking setAttribute exercises the response-attrs path.
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = startChat(handler);
    handler.handleLLMEnd(
      llmResult(
        makeAIMessage("ok", { usage: { input_tokens: 4, output_tokens: 2 } })
      ),
      runId
    );

    const chatSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("chat "));
    expect(chatSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
  });

  it("test_handleLLMError_record_error_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "recordException"),
    });

    const runId = startChat(handler);
    handler.handleLLMError(new Error("llm boom"), runId);

    const chatSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("chat "));
    expect(chatSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });
});

// ─── handleToolStart / handleToolEnd / handleToolError ───────────────────────

describe("Tool callbacks — telemetry fault isolation", () => {
  it("test_handleToolStart_set_attribute_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = randomUUID();
    handler.handleToolStart(
      serialized("search"),
      "query=hi",
      runId,
      undefined,
      undefined,
      undefined,
      "search"
    );

    expect(getRuns(handler).has(runId)).toBe(true);
    handler.handleToolEnd("ok", runId);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleToolEnd_set_status_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setStatus"),
    });

    const runId = startTool(handler);
    handler.handleToolEnd("ok", runId);

    const toolSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("execute_tool "));
    expect(toolSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleToolError_record_error_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "recordException"),
    });

    const runId = startTool(handler);
    handler.handleToolError(new Error("tool boom"), runId);

    const toolSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("execute_tool "));
    expect(toolSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });
});

// ─── handleRetrieverStart / handleRetrieverEnd / handleRetrieverError ────────

describe("Retriever callbacks — telemetry fault isolation", () => {
  it("test_handleRetrieverStart_set_attribute_throws_does_not_propagate", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setAttribute"),
    });

    const runId = randomUUID();
    handler.handleRetrieverStart(
      serialized("Chroma"),
      "what is x?",
      runId,
      undefined,
      undefined,
      undefined,
      "vector-search"
    );

    expect(getRuns(handler).has(runId)).toBe(true);
    handler.handleRetrieverEnd([{ pageContent: "x" }], runId);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleRetrieverEnd_set_status_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "setStatus"),
    });

    const runId = startRetriever(handler);
    handler.handleRetrieverEnd([{ pageContent: "a" }, { pageContent: "b" }], runId);

    const retrievalSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("retrieval "));
    expect(retrievalSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });

  it("test_handleRetrieverError_record_error_throws_span_still_ended", () => {
    const { handler, harness } = buildHandler({
      spanFactory: (real) => new ThrowingSpan(real, "recordException"),
    });

    const runId = startRetriever(handler);
    handler.handleRetrieverError(new Error("retriever boom"), runId);

    const retrievalSpans = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("retrieval "));
    expect(retrievalSpans).toHaveLength(1);
    expect(getRuns(handler).has(runId)).toBe(false);
    expectWarn(harness.capturedCalls);
  });
});

// ─── State consistency ──────────────────────────────────────────────────────

describe("StructCallbackHandler — state consistency", () => {
  it("test_callback_handler_with_missing_run_state", () => {
    const { handler } = buildHandler();

    const bogus = randomUUID();
    // None of these must throw — the handler treats missing run state as a
    // no-op (defensive: LangChain may send end/error for runs we never saw).
    handler.handleChainEnd({}, bogus);
    handler.handleChainError(new Error("nope"), bogus);
    handler.handleLLMEnd(llmResult(makeAIMessage("ok")), bogus);
    handler.handleLLMError(new Error("nope"), bogus);
    handler.handleToolEnd("ok", bogus);
    handler.handleToolError(new Error("nope"), bogus);
    handler.handleRetrieverEnd([], bogus);
    handler.handleRetrieverError(new Error("nope"), bogus);
  });

  it("test_callback_handler_under_concurrent_runs_one_failing", () => {
    const { sdk, spanExporter } = buildSdk();
    const realTracer = sdk.getTracer("struct-sdk-langchain");
    const okHandler = new StructCallbackHandler(
      sdk,
      realTracer,
      sdk.emitEvents ? sdk.getLogger("struct-sdk-langchain") : undefined
    );
    const boomTracer: Tracer = {
      startSpan(): Span {
        throw new Error("start span boom");
      },
      startActiveSpan: ((..._args: unknown[]) => {
        throw new Error("start span boom");
      }) as Tracer["startActiveSpan"],
    };
    const badHandler = new StructCallbackHandler(
      sdk,
      boomTracer,
      sdk.emitEvents ? sdk.getLogger("struct-sdk-langchain") : undefined
    );

    const okRun = startChain(okHandler, "GoodChain");
    const badRun = randomUUID();
    badHandler.handleChainStart(
      serialized("CompiledStateGraph"),
      { messages: [] },
      badRun,
      undefined,
      undefined,
      undefined,
      undefined,
      "BadChain"
    );

    // Bad chain: span creation failed, no run state inserted.
    expect(getRuns(badHandler).has(badRun)).toBe(false);
    // Good chain: run state present.
    expect(getRuns(okHandler).has(okRun)).toBe(true);

    // End both — neither should raise.
    badHandler.handleChainEnd({}, badRun);
    okHandler.handleChainEnd({}, okRun);

    const finished = spanExporter.getFinishedSpans();
    expect(finished.filter((s) => s.name === "invoke_agent GoodChain")).toHaveLength(1);
    expect(finished.filter((s) => s.name === "invoke_agent BadChain")).toHaveLength(0);
  });
});

// ─── raiseError contract ─────────────────────────────────────────────────────

describe("StructCallbackHandler — raiseError contract", () => {
  it("test_handler_raiseError_is_false", () => {
    // LangChain reads `raiseError` to decide whether a callback throw should
    // abort the user's run. The handler MUST keep this `false` because the
    // hardening above already ensures callbacks never throw — but a true
    // here would tell LangChain to wrap our (impossible) throws into the
    // user's call.
    const { handler } = buildHandler();
    expect((handler as unknown as { raiseError: boolean }).raiseError).toBe(
      false
    );
  });
});

// ─── Healthy path regression ────────────────────────────────────────────────

describe("StructCallbackHandler — healthy path", () => {
  it("test_healthy_chain_start_end_creates_and_exports_span", () => {
    const { handler, harness } = buildHandler();

    const runId = randomUUID();
    handler.handleChainStart(
      serialized("CompiledStateGraph"),
      { messages: [] },
      runId,
      undefined,
      undefined,
      { thread_id: "session-xyz" },
      undefined,
      "HealthyChain"
    );
    handler.handleChainEnd({}, runId);

    const finished = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name === "invoke_agent HealthyChain");
    expect(finished).toHaveLength(1);
    const attrs = finished[0].attributes;
    expect(attrs["gen_ai.operation.name"]).toBe("invoke_agent");
    // No chat run occurred under this chain — provider omitted, never
    // the framework name "langchain".
    expect(attrs["gen_ai.provider.name"]).toBeUndefined();
    expect(attrs["gen_ai.agent.name"]).toBe("HealthyChain");
    expect(attrs["gen_ai.conversation.id"]).toBe("session-xyz");
    expect(finished[0].status.code).toBe(1); // OK
    // No WARN emitted on the healthy path.
    expect(harness.capturedCalls.filter((c) => c.level === "warn")).toHaveLength(0);
  });

  it("test_healthy_llm_start_end_creates_and_exports_span", () => {
    const { handler, harness } = buildHandler();

    const runId = randomUUID();
    handler.handleChatModelStart(
      serialized("ChatAnthropic"),
      [[makeMessage("user", "hi")]],
      runId,
      undefined,
      {
        invocation_params: {
          model: "claude-3-5-sonnet",
          temperature: 0.5,
          max_tokens: 256,
        },
      }
    );
    handler.handleLLMEnd(
      llmResult(
        makeAIMessage("hello", {
          usage: { input_tokens: 4, output_tokens: 2 },
          finishReason: "end_turn",
        })
      ),
      runId
    );

    const finished = harness.spanExporter
      .getFinishedSpans()
      .filter((s) => s.name.startsWith("chat "));
    expect(finished).toHaveLength(1);
    const attrs = finished[0].attributes;
    expect(attrs["gen_ai.operation.name"]).toBe("chat");
    expect(attrs["gen_ai.request.model"]).toBe("claude-3-5-sonnet");
    expect(attrs["gen_ai.usage.input_tokens"]).toBe(4);
    expect(attrs["gen_ai.usage.output_tokens"]).toBe(2);
    expect(finished[0].status.code).toBe(1); // OK
    expect(harness.capturedCalls.filter((c) => c.level === "warn")).toHaveLength(0);
  });
});

// ─── LangChain's own object for each run ─────────────────────────────────────

describe("LangChain's own object for each run — telemetry fault isolation", () => {
  it("the app gets it even if Struct can't watch it", async () => {
    const run = Object.defineProperty({ runId: "run" }, "handlers", { get() { throw new Error("unreadable"); } });
    class CallbackManager {
      static configure() {}
      async handleChainStart() {
        return run;
      }
    }
    expect(patchCallbacksCopy(buildSdk().sdk, { CallbackManager })).toBe(true);
    expect(await new CallbackManager().handleChainStart()).toBe(run);
  });

  it("Struct's handler is still added if the functions that make it can't be replaced", () => {
    class CallbackManager {
      static configure(handlers?: unknown[]) {
        return handlers;
      }
      async handleChainStart() {}
    }
    Object.freeze(CallbackManager.prototype);
    expect(patchCallbacksCopy(buildSdk().sdk, { CallbackManager })).toBe(true);
    expect(CallbackManager.configure()).toEqual([expect.any(StructCallbackHandler)]);
  });
});
