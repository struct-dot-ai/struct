import { describe, expect, it } from "vitest";
import { SpanStatusCode } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import {
  AIMessage,
  AIMessageChunk,
  HumanMessage,
  SystemMessage,
  ToolMessage,
} from "@langchain/core/messages";

import {
  detectModel,
  detectProvider,
  extractInputMessages,
  extractThreadId,
  extractToolCallId,
  langchainMessageToRoleAndParts,
  mergeChunks,
} from "../../src/integrations/langchain-content.js";
import {
  runWithContext,
  getPendingToolCalls,
  pushPendingToolCalls,
} from "../../src/context.js";
import { _wrapIteratorWithSuppressionForTest } from "../../src/integrations/langchain.js";
import { StructCallbackHandler } from "../../src/integrations/langchain-callback.js";
import { StructSDK } from "../../src/core.js";
import { findSpan, getAttr } from "../helpers/span-assertions.js";

/**
 * Construct a real `StructCallbackHandler` wired to an in-memory span
 * exporter — used by the `handleToolEnd` status-detection tests below,
 * which need to drive the handler directly (not just its pure content
 * helpers) and inspect the resulting span.
 */
function createHandlerHarness(): {
  handler: StructCallbackHandler;
  spanExporter: InMemorySpanExporter;
} {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-langchain",
    endpoint: "http://localhost:4318",
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  const tracer = sdk.getTracer("struct-sdk-langchain");
  const otelLogger = sdk.emitEvents
    ? sdk.getLogger("struct-sdk-langchain")
    : undefined;
  const handler = new StructCallbackHandler(sdk, tracer, otelLogger);
  return { handler, spanExporter };
}

describe("LangChain content helpers", () => {
  describe("detectProvider", () => {
    it("recognizes known class names", () => {
      class ChatOpenAI {}
      class ChatAnthropic {}
      class ChatGoogleGenerativeAI {}
      class ChatMistralAI {}
      expect(detectProvider(new ChatOpenAI())).toBe("openai");
      expect(detectProvider(new ChatAnthropic())).toBe("anthropic");
      // OTel registry values: gcp.gemini (not gcp.generative_ai) and
      // mistral_ai (not mistral). Must match struct-sdk-python.
      expect(detectProvider(new ChatGoogleGenerativeAI())).toBe("gcp.gemini");
      expect(detectProvider(new ChatMistralAI())).toBe("mistral_ai");
    });

    it("falls back to _llmType()", () => {
      const model = { _llmType: () => "anthropic" };
      expect(detectProvider(model)).toBe("anthropic");
    });

    it("returns langchain for unknown", () => {
      class CustomModel {}
      expect(detectProvider(new CustomModel())).toBe("langchain");
    });
  });

  describe("detectModel", () => {
    it("reads modelName first", () => {
      expect(detectModel({ modelName: "gpt-4o" })).toBe("gpt-4o");
    });

    it("falls back to model", () => {
      expect(detectModel({ model: "claude-3-5-sonnet" })).toBe(
        "claude-3-5-sonnet"
      );
    });

    it("falls back to modelId", () => {
      expect(detectModel({ modelId: "amazon.titan" })).toBe("amazon.titan");
    });

    it("returns unknown when none set", () => {
      expect(detectModel({})).toBe("unknown");
    });
  });

  describe("extractInputMessages", () => {
    it("passes through message arrays", () => {
      const msgs = [new HumanMessage("hi")];
      expect(extractInputMessages(msgs)).toBe(msgs);
    });

    it("wraps strings as user messages", () => {
      expect(extractInputMessages("hello")).toEqual([
        { role: "user", content: "hello" },
      ]);
    });

    it("extracts messages from { messages: [...] } dict", () => {
      const msgs = [new HumanMessage("hi")];
      expect(extractInputMessages({ messages: msgs })).toEqual(msgs);
    });

    it("returns [] for null", () => {
      expect(extractInputMessages(null)).toEqual([]);
      expect(extractInputMessages(undefined)).toEqual([]);
    });
  });

  describe("extractThreadId", () => {
    it("reads from args[1] (positional config)", () => {
      const config = { configurable: { thread_id: "conv-abc" } };
      expect(extractThreadId([{ messages: [] }, config])).toBe("conv-abc");
    });

    it("returns undefined when no config", () => {
      expect(extractThreadId([{ messages: [] }])).toBeUndefined();
    });

    it("returns undefined when no thread_id", () => {
      expect(extractThreadId([{}, { configurable: {} }])).toBeUndefined();
    });

    it("ignores non-string thread_id", () => {
      expect(
        extractThreadId([{}, { configurable: { thread_id: 123 } }])
      ).toBeUndefined();
    });
  });

  describe("extractToolCallId", () => {
    it("reads .id from ToolCall dict", () => {
      expect(
        extractToolCallId([
          { name: "search", args: { q: "t" }, id: "call_abc", type: "tool_call" },
        ])
      ).toBe("call_abc");
    });

    it("returns undefined for plain string input", () => {
      expect(extractToolCallId(["plain"])).toBeUndefined();
    });

    it("returns undefined for dict without id", () => {
      expect(extractToolCallId([{ query: "t" }])).toBeUndefined();
    });
  });

  describe("langchainMessageToRoleAndParts", () => {
    it("handles plain dict messages", () => {
      const r = langchainMessageToRoleAndParts({ role: "user", content: "hi" });
      expect(r.role).toBe("user");
      expect(r.parts).toEqual([{ type: "text", content: "hi" }]);
    });

    it("handles HumanMessage", () => {
      const r = langchainMessageToRoleAndParts(new HumanMessage("what is 2+2?"));
      expect(r.role).toBe("user");
      expect(r.parts.some((p) => p.type === "text")).toBe(true);
    });

    it("handles SystemMessage", () => {
      const r = langchainMessageToRoleAndParts(new SystemMessage("you are helpful"));
      expect(r.role).toBe("system");
    });

    it("handles AIMessage with tool_calls", () => {
      const msg = new AIMessage({
        content: "",
        tool_calls: [
          { name: "calculator", id: "tc_123", args: { expr: "2+2" }, type: "tool_call" },
        ],
      });
      const r = langchainMessageToRoleAndParts(msg);
      expect(r.role).toBe("assistant");
      const toolParts = r.parts.filter((p) => p.type === "tool_call");
      expect(toolParts).toHaveLength(1);
      expect(toolParts[0].name).toBe("calculator");
      expect(toolParts[0].id).toBe("tc_123");
    });

    it("handles ToolMessage", () => {
      const r = langchainMessageToRoleAndParts(
        new ToolMessage({ content: "4", tool_call_id: "tc_123" })
      );
      expect(r.role).toBe("tool");
      expect(r.parts[0].type).toBe("tool_call_response");
      expect(r.parts[0].id).toBe("tc_123");
      expect(r.parts[0].response).toBe("4");
    });
  });

  describe("mergeChunks", () => {
    it("concatenates AIMessageChunks", () => {
      const c1 = new AIMessageChunk({ content: "Hel" });
      const c2 = new AIMessageChunk({ content: "lo!" });
      const result = mergeChunks([c1, c2]);
      expect((result as AIMessageChunk).content).toBe("Hello!");
    });

    it("returns null for empty array", () => {
      expect(mergeChunks([])).toBeNull();
    });

    it("returns the single chunk if only one", () => {
      const c = new AIMessageChunk({ content: "hi" });
      expect((mergeChunks([c]) as AIMessageChunk).content).toBe("hi");
    });
  });
});

describe("LangChain pending-tool-call bridge", () => {
  it("records tool calls into ALS slot", () => {
    runWithContext({ pendingToolCalls: {} }, () => {
      pushPendingToolCalls([
        ["search", "tc_1"],
        ["calculate", "tc_2"],
        ["search", "tc_3"],
      ]);
      const pending = getPendingToolCalls();
      expect(pending).toBeDefined();
      expect(pending!.search).toEqual(["tc_1", "tc_3"]);
      expect(pending!.calculate).toEqual(["tc_2"]);
    });
  });
});

describe("mutation guard: frozen Symbol.asyncIterator on the LangChain stream shadow (review round 2)", () => {
  // Same hazard class as anthropic.ts's Task-10 frozen-stream fixes
  // (instrumentRawStream / instrumentSyncIterable), THIRD site: the
  // BaseChatModel.stream suppression shadow assigns Symbol.asyncIterator on
  // the object returned by LangChain's own `Runnable.prototype.stream`
  // (a host-owned IterableReadableStream-like value). If that object is
  // frozen/sealed, the bare assignment throws a TypeError in strict mode —
  // turning the customer's successful `.stream()` call into a hard failure.
  // The fix wraps the assignment in try/catch: on failure, the stream's own
  // iterator is left completely untouched (degraded suppression is
  // acceptable; breaking the host is not).
  const events = [1, 2, 3];

  it("frozen IterableReadableStream-like object: assignment does not throw, same object identity, iteration untouched", async () => {
    const originalIterFn = async function* () {
      yield* events;
    };
    const frozenStream = Object.freeze({
      [Symbol.asyncIterator]: originalIterFn,
    });

    expect(() => {
      _wrapIteratorWithSuppressionForTest(frozenStream, { suppressGenAi: true });
    }).not.toThrow();

    // The failed assignment never took effect — same function reference,
    // same object identity, no Proxy/wrapper substitution.
    expect(frozenStream[Symbol.asyncIterator]).toBe(originalIterFn);

    const seen: number[] = [];
    for await (const v of frozenStream as AsyncIterable<number>) {
      seen.push(v);
    }
    expect(seen).toEqual(events);
  });

  it("throwing Symbol.asyncIterator getter: does not throw, leaves the object untouched", () => {
    // Distinct from the frozen case: here reading the property itself throws
    // (a hostile/proxy getter), which happens during the `typeof it[...]` /
    // `.bind(it)` READS that precede the assignment. If those reads sit
    // outside the guard, the throw escapes and rejects the customer's
    // otherwise-successful `.stream()` call. The guard must cover the whole
    // inspect/bind/install sequence, not just the assignment.
    const boobyTrapped = {};
    Object.defineProperty(boobyTrapped, Symbol.asyncIterator, {
      get() {
        throw new Error("hostile asyncIterator getter");
      },
      configurable: true,
    });

    expect(() => {
      _wrapIteratorWithSuppressionForTest(boobyTrapped, { suppressGenAi: true });
    }).not.toThrow();
  });

  it("non-frozen stream: assignment succeeds and next() runs inside the suppressed store", async () => {
    const inner = {
      async *[Symbol.asyncIterator]() {
        yield* events;
      },
    };
    _wrapIteratorWithSuppressionForTest(inner, { suppressGenAi: true });

    const seen: number[] = [];
    for await (const v of inner as unknown as AsyncIterable<number>) {
      seen.push(v);
    }
    expect(seen).toEqual(events);
  });
});

describe("handleToolEnd status detection", () => {
  it("hostile status getter does not mask the MCP flag", () => {
    const { handler, spanExporter } = createHandlerHarness();
    const runId = "run-tool-hostile-1";
    handler.handleToolStart(
      { name: "lookup" } as never,
      '{"q":"x"}',
      runId,
      undefined,
      undefined,
      undefined,
      "lookup"
    );
    const hostile: Record<string, unknown> = { isError: true };
    Object.defineProperty(hostile, "status", {
      get() {
        throw new Error("hostile getter"); // probed first — must not mask isError
      },
    });
    handler.handleToolEnd(hostile, runId);
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
  });

  it("marks tool_error when handleToolEnd receives ToolMessage status=error", () => {
    const { handler, spanExporter } = createHandlerHarness();
    const runId = "run-tool-err-1";
    handler.handleToolStart(
      { name: "lookup" } as never,
      '{"q":"x"}',
      runId,
      undefined,
      undefined,
      undefined,
      "lookup"
    );
    handler.handleToolEnd(
      new ToolMessage({
        content: "entity not found",
        tool_call_id: "call-1",
        status: "error",
      }),
      runId
    );
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
  });

  it("keeps OK status for ToolMessage status=success", () => {
    const { handler, spanExporter } = createHandlerHarness();
    const runId = "run-tool-ok-1";
    handler.handleToolStart(
      { name: "lookup" } as never,
      '{"q":"x"}',
      runId,
      undefined,
      undefined,
      undefined,
      "lookup"
    );
    handler.handleToolEnd(
      new ToolMessage({
        content: "found it",
        tool_call_id: "call-2",
        status: "success",
      }),
      runId
    );
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.OK);
    expect(getAttr(span, "error.type")).toBeUndefined();
  });
});
