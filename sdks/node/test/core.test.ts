import { SpanStatusCode } from "@opentelemetry/api";
import { describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../src/content-capture.js";
import { resetContentCaptureNotice, StructSDK, type InternalLogger } from "../src/core.js";
import { SDK_VERSION } from "../src/version.js";
import { createTestHarness, findSpan, findSpans, getAttr } from "./helpers/span-assertions.js";

describe("StructSDK init", () => {
  it("is not initialized by default", () => {
    const sdk = new StructSDK();
    expect(sdk.initialized).toBe(false);
  });

  it("init() sets initialized", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(sdk.initialized).toBe(true);
  });

  it("init() stores config", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-abc123", endpoint: "http://custom:4318" });
    expect(sdk.ingestKey).toBe("pk-abc123");
    expect(sdk.endpoint).toBe("http://custom:4318");
  });

  it("trims trailing slash from endpoint", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318/" });
    expect(sdk.endpoint).toBe("http://localhost:4318");
  });

  it("double-init is a no-op", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    sdk.init({ ingestKey: "pk-different", endpoint: "http://other:4318" });
    expect(sdk.ingestKey).toBe("pk-test");
    expect(sdk.endpoint).toBe("http://localhost:4318");
  });

  it("getTracer() before init throws", () => {
    const sdk = new StructSDK();
    expect(() => sdk.getTracer()).toThrow(/Call struct\.init/);
  });

  it("getLogger() before init throws", () => {
    const sdk = new StructSDK();
    expect(() => sdk.getLogger()).toThrow(/Call struct\.init/);
  });

  it("getTracer() after init returns a tracer", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(sdk.getTracer("test")).toBeDefined();
  });
});

describe("ContentCaptureMode", () => {
  it("defaults to None", () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(sdk.contentCapture).toBe(ContentCaptureMode.None);
    expect(sdk.captureContent).toBe(false);
    expect(sdk.emitEvents).toBe(false);
    expect(sdk.emitSpanContent).toBe(false);
  });

  it("captureContent=true sets EventOnly", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      captureContent: true,
    });
    expect(sdk.contentCapture).toBe(ContentCaptureMode.EventOnly);
  });

  it("captureContent=false sets None", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      captureContent: false,
    });
    expect(sdk.contentCapture).toBe(ContentCaptureMode.None);
  });

  it("explicit contentCapture overrides captureContent bool", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      captureContent: false,
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    expect(sdk.contentCapture).toBe(ContentCaptureMode.SpanAndEvent);
  });

  it("EventOnly: emitEvents=true, emitSpanContent=false", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.EventOnly,
    });
    expect(sdk.emitEvents).toBe(true);
    expect(sdk.emitSpanContent).toBe(false);
  });

  it("SpanOnly: emitEvents=false, emitSpanContent=true", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.SpanOnly,
    });
    expect(sdk.emitEvents).toBe(false);
    expect(sdk.emitSpanContent).toBe(true);
  });

  it("SpanAndEvent enables both", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    expect(sdk.emitEvents).toBe(true);
    expect(sdk.emitSpanContent).toBe(true);
  });

  it("None disables both", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.None,
    });
    expect(sdk.emitEvents).toBe(false);
    expect(sdk.emitSpanContent).toBe(false);
    expect(sdk.captureContent).toBe(false);
  });

  it("EventOnly: captureContent backward-compat is true", () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.EventOnly,
    });
    expect(sdk.captureContent).toBe(true);
  });

  it("logs a one-time warning when content capture is explicitly turned on and never throws", () => {
    resetContentCaptureNotice();
    const warns: string[] = [];
    const logger: InternalLogger = {
      info: () => {},
      warn: (msg) => warns.push(msg),
      debug: () => {},
    };

    const off = new StructSDK();
    Object.defineProperty(off, "_internalLogger", { value: logger });
    off.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    expect(warns).toEqual([]);

    const first = new StructSDK();
    Object.defineProperty(first, "_internalLogger", { value: logger });
    first.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.EventOnly,
    });
    expect(warns).toHaveLength(1);
    expect(warns[0]).toContain("contentCapture=event_only");

    const second = new StructSDK();
    Object.defineProperty(second, "_internalLogger", { value: logger });
    second.init({
      ingestKey: "pk-test",
      endpoint: "http://localhost:4318",
      captureContent: true,
    });
    expect(warns).toHaveLength(1);

    resetContentCaptureNotice();
    const throwingLogger: InternalLogger = {
      info: () => {},
      warn: () => {
        throw new Error("host console.warn boom");
      },
      debug: () => {},
    };
    const safeSdk = new StructSDK();
    Object.defineProperty(safeSdk, "_internalLogger", { value: throwingLogger });
    expect(() =>
      safeSdk.init({
        ingestKey: "pk-test",
        endpoint: "http://localhost:4318",
        contentCapture: ContentCaptureMode.SpanOnly,
      })
    ).not.toThrow();
    expect(safeSdk.initialized).toBe(true);

    // Hostile throwing accessor on the contentCaptureNoticeLogged slot must not escape init().
    const stateKey = Symbol.for("@struct-ai/sdk.state/1");
    resetContentCaptureNotice();
    const stateObj = (globalThis as Record<symbol, Record<string, unknown>>)[stateKey] ?? {};
    Object.defineProperty(stateObj, "contentCaptureNoticeLogged", {
      configurable: true,
      get() {
        throw new Error("hostile notice getter");
      },
      set() {
        throw new Error("hostile notice setter");
      },
    });
    try {
      const hostileSlotSdk = new StructSDK();
      expect(() =>
        hostileSlotSdk.init({
          ingestKey: "pk-test",
          endpoint: "http://localhost:4318",
          contentCapture: ContentCaptureMode.EventOnly,
        })
      ).not.toThrow();
      expect(hostileSlotSdk.initialized).toBe(true);
    } finally {
      delete stateObj.contentCaptureNoticeLogged;
    }
  });
});

describe("No-op when uninitialized", () => {
  it("agent() runs fn without creating spans", async () => {
    const sdk = new StructSDK();
    const result = await sdk.agent({ name: "x" }, async () => 42);
    expect(result).toBe(42);
  });

  it("tool() runs fn without creating spans", async () => {
    const sdk = new StructSDK();
    const result = await sdk.tool({ name: "y" }, async () => 5 * 2);
    expect(result).toBe(10);
  });
});

describe("Agent spans", () => {
  it("creates invoke_agent span with attributes", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "checkout" }, async () => "done");
    const span = findSpan(spanExporter, "invoke_agent checkout");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.operation.name")).toBe("invoke_agent");
    // No chat call ran inside this agent — no provider is known, so the
    // attribute is omitted (never a framework name like "struct").
    expect(getAttr(span!, "gen_ai.provider.name")).toBeUndefined();
    expect(getAttr(span!, "gen_ai.agent.name")).toBe("checkout");
    expect(span!.status.code).toBe(SpanStatusCode.OK);
  });

  it("uses provided sessionId", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "search", sessionId: "sess-123" }, async () => {});
    const span = findSpan(spanExporter, "invoke_agent search")!;
    expect(getAttr(span, "gen_ai.conversation.id")).toBe("sess-123");
  });

  it("top-level agent with no sessionId is session-less (no gen_ai.conversation.id, no uuid fabricated)", async () => {
    // REPLACES the old "generates UUID when sessionId not provided" test,
    // which asserted the pre-parity divergent behavior (TS minted a
    // randomUUID(); python never fabricates one — spec:
    // struct-sdk-python/src/struct_sdk/core.py:638-644). A top-level agent
    // run with no explicit id and no enclosing ambient session must be
    // SESSION-LESS: no gen_ai.conversation.id attribute at all, and a tool
    // nested inside it must also omit conversation.id (it reads the same
    // session-less ALS store).
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "anon" }, async () => {
      await sdk.tool({ name: "inner-tool" }, async () => {});
    });
    const span = findSpan(spanExporter, "invoke_agent anon")!;
    const toolSpan = findSpan(spanExporter, "execute_tool inner-tool")!;
    expect(getAttr(span, "gen_ai.conversation.id")).toBeUndefined();
    expect(getAttr(toolSpan, "gen_ai.conversation.id")).toBeUndefined();
  });

  it("gen_ai.agent.id is opt-in via agentId option", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "with-id", agentId: "agent-v1" }, async () => {});
    await sdk.agent({ name: "no-id" }, async () => {});

    const withId = findSpan(spanExporter, "invoke_agent with-id")!;
    const noId = findSpan(spanExporter, "invoke_agent no-id")!;

    expect(getAttr(withId, "gen_ai.agent.id")).toBe("agent-v1");
    // Must NOT auto-derive agent.id from session/conversation id.
    expect(getAttr(noId, "gen_ai.agent.id")).toBeUndefined();
  });

  it("does not emit legacy session.id attribute", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "clean", sessionId: "abc" }, async () => {
      await sdk.tool({ name: "t" }, async () => {});
    });
    const agent = findSpan(spanExporter, "invoke_agent clean")!;
    const tool = findSpan(spanExporter, "execute_tool t")!;
    expect(getAttr(agent, "session.id")).toBeUndefined();
    expect(getAttr(tool, "session.id")).toBeUndefined();
  });

  it("records error on exception", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await expect(
      sdk.agent({ name: "failing" }, async () => {
        throw new Error("boom");
      })
    ).rejects.toThrow("boom");
    const span = findSpan(spanExporter, "invoke_agent failing")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("Error");
  });

  it("sets metadata attributes", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent(
      { name: "meta-agent", metadata: { repo: "checkout", pr: "123" } },
      async () => {}
    );
    const span = findSpan(spanExporter, "invoke_agent meta-agent")!;
    expect(getAttr(span, "struct.metadata.repo")).toBe("checkout");
    expect(getAttr(span, "struct.metadata.pr")).toBe("123");
  });

  it("nested agents set parent_session_id", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "outer-sess" }, async () => {
      await sdk.agent({ name: "inner", sessionId: "inner-sess" }, async () => {});
    });
    const inner = findSpan(spanExporter, "invoke_agent inner")!;
    expect(getAttr(inner, "struct.agent.parent_session_id")).toBe("outer-sess");
  });

  it("nested agent with no explicit id inherits ambient conversation.id, no parent_session_id stamped", async () => {
    // Parity: struct-sdk-python core.py:635-637 (ambient inheritance) +
    // :741-745 (no stamp when enclosing id == resolved id).
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "outer-sess" }, async () => {
      await sdk.agent({ name: "inner" }, async () => {}); // no explicit id -> inherit
    });
    const outer = findSpan(spanExporter, "invoke_agent outer")!;
    const inner = findSpan(spanExporter, "invoke_agent inner")!;
    expect(getAttr(outer, "gen_ai.conversation.id")).toBe("outer-sess");
    expect(getAttr(inner, "gen_ai.conversation.id")).toBe("outer-sess");
    expect(getAttr(inner, "struct.agent.parent_session_id")).toBeUndefined();
  });

  it("inlined subagent (explicit shared sessionId) does NOT get parent_session_id (parity fix)", async () => {
    // UPDATED from the old test "inlined subagent (explicit shared
    // sessionId) still gets parent_session_id linkage", which asserted
    // divergent TS-only behavior (always stamping parent_session_id, even
    // when the value matches). Python's _AgentContext
    // (struct-sdk-python/src/struct_sdk/core.py:729-745) stamps
    // struct.agent.parent_session_id ONLY when the enclosing session
    // DIFFERS from this agent's own resolved session id. An inline nested
    // agent (same session, whether via explicit same id or ambient
    // inheritance) already has its parent relationship encoded by the OTel
    // span tree (ParentSpanId) — stamping parent_session_id === own
    // sessionId would be self-referential noise.
    //
    // Note: the LangChain auto-instrumentation handler
    // (src/integrations/langchain-callback.ts) intentionally KEEPS the old
    // always-stamp behavior for its own (documented) reasons — that is a
    // separate code path from manual struct.agent() and is untouched here.
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "shared-conv" }, async () => {
      await sdk.agent({ name: "inner", sessionId: "shared-conv" }, async () => {});
    });
    const outer = findSpan(spanExporter, "invoke_agent outer")!;
    const inner = findSpan(spanExporter, "invoke_agent inner")!;
    expect(getAttr(outer, "gen_ai.conversation.id")).toBe("shared-conv");
    expect(getAttr(inner, "gen_ai.conversation.id")).toBe("shared-conv");
    expect(getAttr(inner, "struct.agent.parent_session_id")).toBeUndefined();
    expect(getAttr(outer, "struct.agent.parent_session_id")).toBeUndefined();
  });

  it("agent + tool spans share one trace and parent correctly", async () => {
    // Regression guard: without explicit parent-context threading every
    // span would start its own trace because the SDK doesn't register a
    // global OTel context manager (by design — stays neutral in
    // multi-tenant OTel setups).
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "root", sessionId: "sess-1" }, async () => {
      await sdk.tool({ name: "t1" }, async () => {});
      await sdk.tool({ name: "t2" }, async () => {});
    });
    const agent = findSpan(spanExporter, "invoke_agent root")!;
    const t1 = findSpan(spanExporter, "execute_tool t1")!;
    const t2 = findSpan(spanExporter, "execute_tool t2")!;

    expect(t1.spanContext().traceId).toBe(agent.spanContext().traceId);
    expect(t2.spanContext().traceId).toBe(agent.spanContext().traceId);
    // OTel SDK 1.x stores parent on `.parentSpanId`; 2.x on `.parentSpanContext`.
    const parentOf = (s: typeof t1): string | undefined =>
      (s as unknown as { parentSpanId?: string }).parentSpanId ??
      (s as unknown as { parentSpanContext?: { spanId: string } }).parentSpanContext?.spanId;
    expect(parentOf(t1)).toBe(agent.spanContext().spanId);
    expect(parentOf(t2)).toBe(agent.spanContext().spanId);
  });
});

describe("Tool spans", () => {
  it("creates execute_tool span", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const result = await sdk.tool({ name: "search" }, async () => ["r1"]);
    expect(result).toEqual(["r1"]);
    const span = findSpan(spanExporter, "execute_tool search")!;
    expect(getAttr(span, "gen_ai.operation.name")).toBe("execute_tool");
    expect(getAttr(span, "gen_ai.tool.name")).toBe("search");
    expect(span.status.code).toBe(SpanStatusCode.OK);
  });

  it("sets tool_call_id when provided explicitly", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.tool({ name: "fetch", toolCallId: "call-456" }, async () => {});
    const span = findSpan(spanExporter, "execute_tool fetch")!;
    expect(getAttr(span, "gen_ai.tool.call.id")).toBe("call-456");
  });

  it("records error", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await expect(
      sdk.tool({ name: "bad-tool" }, async () => {
        throw new Error("network error");
      })
    ).rejects.toThrow("network error");
    const span = findSpan(spanExporter, "execute_tool bad-tool")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("Error");
  });

  it("marks tool_error when result signals isError (MCP shape)", async () => {
    // Content-derived status messages are SPAN content — they need a
    // span-content mode (EventOnly and None yield the fixed literal).
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    const result = await sdk.tool({ name: "lookup" }, async () => ({
      isError: true,
      content: [{ type: "text", text: "entity not found" }],
    }));
    expect((result as { isError: boolean }).isError).toBe(true);
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(span.status.message).toBe("entity not found");
    expect(getAttr(span, "error.type")).toBe("tool_error");
  });

  it("marks tool_error on snake_case is_error", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      is_error: true,
      content: "rate limited",
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(span.status.message).toBe("rate limited");
    expect(getAttr(span, "error.type")).toBe("tool_error");
  });

  it("hostile getter on the first-probed alias does not mask the other", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const hostile: Record<string, unknown> = { is_error: true };
    Object.defineProperty(hostile, "isError", {
      get() {
        throw new Error("hostile getter"); // probed first — must not mask is_error
      },
      enumerable: false,
    });
    await sdk.tool({ name: "lookup" }, async () => hostile);
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
  });

  it("EventOnly routes content off spans: fixed message, result attr kept", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.EventOnly,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      is_error: true,
      content: "sensitive detail",
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
    expect(span.status.message).toBe("tool returned is_error=true");
    expect(String(getAttr(span, "gen_ai.tool.call.result"))).toContain(
      "sensitive detail"
    );
  });

  it("does NOT trigger on truthy non-boolean is_error", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.tool({ name: "lookup" }, async () => ({ is_error: "yes" }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.OK);
    expect(getAttr(span, "error.type")).toBeUndefined();
  });

  it("does NOT trigger on isError false or non-object results", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.tool({ name: "a" }, async () => ({ isError: false }));
    await sdk.tool({ name: "b" }, async () => "plain string result");
    for (const name of ["execute_tool a", "execute_tool b"]) {
      const span = findSpan(spanExporter, name)!;
      expect(span.status.code).toBe(SpanStatusCode.OK);
      expect(getAttr(span, "error.type")).toBeUndefined();
    }
  });

  it("still captures gen_ai.tool.call.result for error results", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.EventOnly,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      isError: true,
      content: "nope",
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(getAttr(span, "gen_ai.tool.call.result")).toContain("nope");
  });

  it("does not reject the host call on a hostile isError getter", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const hostile = Object.defineProperty({}, "isError", {
      get() {
        throw new Error("hostile getter");
      },
    });
    const result = await sdk.tool({ name: "lookup" }, async () => hostile);
    expect(result).toBe(hostile);
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.OK);
    expect(getAttr(span, "error.type")).toBeUndefined();
  });

  it("skips empty-string text items when extracting the error message", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      isError: true,
      content: [{ text: "" }, { text: "real error" }],
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
    expect(span.status.message).toBe("real error");
  });

  it("hostile content proxy neither crashes the host nor leaves status UNSET", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    const evil = new Proxy([{ text: "unreachable" }], {
      get() {
        throw new Error("hostile trap");
      },
    });
    const payload = { is_error: true, content: evil };
    const result = await sdk.tool({ name: "lookup" }, async () => payload);
    expect(result).toBe(payload);
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
    expect(span.status.message).toBe("tool returned is_error=true");
  });

  it("bounds status-message traversal at 20 items", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    const content: Array<Record<string, unknown>> = Array.from(
      { length: 25 },
      () => ({})
    );
    content.push({ text: "beyond the cap" });
    await sdk.tool({ name: "lookup" }, async () => ({
      is_error: true,
      content,
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(span.status.message).toBe("tool returned is_error=true");
  });

  it("detects tool_error even with content capture disabled", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.None,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      is_error: true,
      content: "nope",
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBe("tool_error");
    expect(getAttr(span, "gen_ai.tool.call.result")).toBeUndefined();
    expect(span.status.message).toBe("tool returned is_error=true");
  });

  it("falls back to the fixed message when only empty text exists", async () => {
    // SpanAndEvent so the fallback is exercised through extraction, not
    // through the EventOnly routing gate.
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.SpanAndEvent,
    });
    await sdk.tool({ name: "lookup" }, async () => ({
      isError: true,
      content: [{ text: "" }],
    }));
    const span = findSpan(spanExporter, "execute_tool lookup")!;
    expect(span.status.message).toBe("tool returned is_error=true");
  });

  it("inherits conversation.id from parent agent", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "parent", sessionId: "sess-parent" }, async () => {
      await sdk.tool({ name: "child-tool" }, async () => {});
    });
    const toolSpan = findSpans(spanExporter, "execute_tool")[0];
    expect(getAttr(toolSpan, "gen_ai.conversation.id")).toBe("sess-parent");
  });
});

describe("Async support", () => {
  it("async agent callback", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const result = await sdk.agent({ name: "async-agent" }, async () => {
      await new Promise((r) => setTimeout(r, 1));
      return "done";
    });
    expect(result).toBe("done");
    expect(findSpan(spanExporter, "invoke_agent async-agent")).toBeDefined();
  });

  it("sync agent callback still works", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const result = await sdk.agent({ name: "sync-agent" }, () => 7);
    expect(result).toBe(7);
    expect(findSpan(spanExporter, "invoke_agent sync-agent")).toBeDefined();
  });
});

describe("context.ts internals", () => {
  it("snapshotStore materializes the pendingToolCalls slot so post-snapshot pushes are visible to the caller's store", async () => {
    const { runWithContext, snapshotStore, runWithStore, pushPendingToolCalls, popPendingToolCallId } =
      await import("../src/context.js");
    runWithContext({ sessionId: "s" }, () => {
      // no pendingToolCalls yet
      const snap = snapshotStore()!;
      runWithStore(snap, () => pushPendingToolCalls([["t", "id1"]]));
      expect(popPendingToolCallId("t")).toBe("id1"); // visible in the ORIGINAL store
    });
  });
});

describe("Instrumentation scope version", () => {
  it("emitted spans carry SDK_VERSION as instrumentation scope version", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "version-test" }, async () => {});
    const span = findSpan(spanExporter, "invoke_agent version-test")!;
    // Check for instrumentationScope (current OTel SDK) or instrumentationLibrary (legacy)
    const scopeVersion =
      (span as unknown as { instrumentationScope?: { version?: string } }).instrumentationScope?.version ??
      (span as unknown as { instrumentationLibrary?: { version?: string } }).instrumentationLibrary?.version;
    expect(scopeVersion).toBe(SDK_VERSION);
  });
});
