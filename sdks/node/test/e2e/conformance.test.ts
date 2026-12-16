/**
 * Aggregate OTel GenAI conformance suite — TypeScript parity with
 * sdks/python/tests/test_otel_conformance.py.
 *
 * Drives the canonical topology through the shared emission surface (the
 * LangChain callback handler + the manual `struct.agent()`/`struct.tool()`
 * API) and asserts the invariants the Python suite locks:
 *
 *   agent("omni")
 *     -> chat#1 (tool_calls: [read_file:toolu_1, read_file:toolu_2])
 *     -> execute_tool read_file (toolu_1)
 *     -> execute_tool read_file (toolu_2)
 *     -> chat#2 (final answer)
 *     -> subagent("bi")            [nested, spawned as a LangChain sub-graph]
 *          -> chat#3
 *
 * No network calls — all OTel providers are in-memory (span exporter only;
 * this suite is span-only — TS log-event assertions live inline for the
 * `gen_ai.system` vs `gen_ai.provider.name` conformance check, ported
 * because TS's log emitters are real shared surface, not Python-only).
 */
import { SpanKind } from "@opentelemetry/api";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { describe, expect, it } from "vitest";

import { findSpan, findSpans, getAttr } from "../helpers/span-assertions.js";
import { setupLangChainOnly } from "../helpers/e2e-setup.js";

// Minimal LangChain `Serialized` stand-in — same shape used across the
// existing e2e suite (test/e2e/langchain-anthropic.test.ts's `ser` helper).
const ser = (cls: string) =>
  ({ lc: 1, type: "constructor", id: ["langchain", cls] }) as any;

describe("Aggregate OTel GenAI conformance — canonical topology", () => {
  /**
   * Drives: agent("omni") -> chat#1(tool_calls x2) -> 2x execute_tool ->
   * chat#2(final) -> subagent("bi") -> chat#3.
   *
   * Returns the span exporter plus every span the topology emits, keyed by
   * role, so each `it()` below asserts one invariant rather than
   * re-driving the topology per assertion (mirrors the Python file's
   * per-`it` fixture reuse via a shared `handler` fixture).
   */
  async function driveCanonicalTopology() {
    const { spanExporter } = await setupLangChainOnly();
    const { getLangchainHandler } = await import(
      "../../src/integrations/langchain.js"
    );
    const h = getLangchainHandler()!;

    // agent("omni") — top-level chain, no parentRunId.
    h.handleChainStart(
      ser("CompiledStateGraph"),
      { messages: [] },
      "omni-run",
      undefined,
      undefined,
      undefined,
      undefined,
      "omni"
    );

    // chat#1 — returns two tool_calls (parallel read_file invocations).
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[{ _getType: () => "human", content: "read the two files" }]],
      "chat-1",
      "omni-run",
      { invocation_params: { model: "claude-3-5-sonnet" } },
      undefined,
      undefined,
      undefined
    );
    h.handleLLMEnd(
      {
        generations: [
          [
            {
              message: {
                content: "",
                tool_calls: [
                  { name: "read_file", id: "toolu_1", args: { path: "a.txt" } },
                  { name: "read_file", id: "toolu_2", args: { path: "b.txt" } },
                ],
                response_metadata: { stop_reason: "tool_use" },
              },
            },
          ],
        ],
      } as any,
      "chat-1"
    );

    // Two tool executions — each must carry ITS OWN tool_call id, not a
    // shared/duplicated one (metadata.tool_call_id, matching how LangGraph's
    // ToolNode dispatches parallel tool_calls).
    h.handleToolStart(
      ser("StructuredTool"),
      "path=a.txt",
      "tool-1",
      "omni-run",
      undefined,
      { tool_call_id: "toolu_1" },
      "read_file"
    );
    h.handleToolEnd("contents of a.txt", "tool-1");

    h.handleToolStart(
      ser("StructuredTool"),
      "path=b.txt",
      "tool-2",
      "omni-run",
      undefined,
      { tool_call_id: "toolu_2" },
      "read_file"
    );
    h.handleToolEnd("contents of b.txt", "tool-2");

    // chat#2 — final answer, no further tool calls.
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[{ _getType: () => "human", content: "read the two files" }]],
      "chat-2",
      "omni-run",
      { invocation_params: { model: "claude-3-5-sonnet" } },
      undefined,
      undefined,
      undefined
    );
    h.handleLLMEnd(
      {
        generations: [
          [
            {
              message: {
                content: "Here's what the files say.",
                response_metadata: { stop_reason: "end_turn" },
              },
            },
          ],
        ],
      } as any,
      "chat-2"
    );

    // subagent("bi") — spawned as a nested LangGraph sub-graph under omni
    // (parentRunId points at the root agent run directly here; the
    // checkpoint-ns re-parenting-under-a-tool path is exercised separately
    // in langchain-anthropic.test.ts and is out of scope for this aggregate
    // topology, which only needs "is a descendant of the root agent span").
    h.handleChainStart(
      ser("CompiledStateGraph"),
      { messages: [] },
      "bi-run",
      "omni-run",
      undefined,
      undefined,
      undefined,
      "bi"
    );

    // chat#3 — inside the subagent.
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[{ _getType: () => "human", content: "sub-question" }]],
      "chat-3",
      "bi-run",
      { invocation_params: { model: "claude-3-5-haiku" } },
      undefined,
      undefined,
      undefined
    );
    h.handleLLMEnd(
      {
        generations: [
          [
            {
              message: {
                content: "sub-answer",
                response_metadata: { stop_reason: "end_turn" },
              },
            },
          ],
        ],
      } as any,
      "chat-3"
    );

    h.handleChainEnd({}, "bi-run");
    h.handleChainEnd({}, "omni-run");

    return { spanExporter };
  }

  it("exactly one invoke_agent per agent invocation, one chat per LLM call, one execute_tool per tool execution", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    expect(findSpans(spanExporter, "invoke_agent omni")).toHaveLength(1);
    expect(findSpans(spanExporter, "invoke_agent bi")).toHaveLength(1);
    expect(findSpans(spanExporter, "chat claude-3-5-sonnet")).toHaveLength(2); // chat#1 + chat#2
    expect(findSpans(spanExporter, "chat claude-3-5-haiku")).toHaveLength(1); // chat#3
    expect(findSpans(spanExporter, "execute_tool read_file")).toHaveLength(2);
  });

  it("every span in the run carries the SAME gen_ai.conversation.id", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    const conversationId = getAttr(omni, "gen_ai.conversation.id");
    expect(conversationId).toBeDefined();

    const allSpans = [
      omni,
      bi,
      ...findSpans(spanExporter, "chat claude-3-5-sonnet"),
      findSpan(spanExporter, "chat claude-3-5-haiku")!,
      ...findSpans(spanExporter, "execute_tool read_file"),
    ];
    for (const span of allSpans) {
      expect(getAttr(span, "gen_ai.conversation.id")).toBe(conversationId);
    }
  });

  it("orphan spans (no agent, no thread_id, no ambient session) carry NO conversation.id", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const { getLangchainHandler } = await import(
      "../../src/integrations/langchain.js"
    );
    const h = getLangchainHandler()!;

    h.handleToolStart(
      ser("StructuredTool"),
      "module_type=hero",
      "orphan-tool",
      undefined,
      undefined,
      undefined,
      "get_all_module_selectors"
    );
    h.handleToolEnd("result", "orphan-tool");

    const span = findSpan(spanExporter, "execute_tool get_all_module_selectors")!;
    expect(getAttr(span, "gen_ai.conversation.id")).toBeUndefined();
  });

  it("span kinds: chat=CLIENT, tool/agent=INTERNAL", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    const tools = findSpans(spanExporter, "execute_tool read_file");
    const chats = [
      ...findSpans(spanExporter, "chat claude-3-5-sonnet"),
      findSpan(spanExporter, "chat claude-3-5-haiku")!,
    ];

    expect(omni.kind).toBe(SpanKind.INTERNAL);
    expect(bi.kind).toBe(SpanKind.INTERNAL);
    for (const t of tools) expect(t.kind).toBe(SpanKind.INTERNAL);
    for (const c of chats) expect(c.kind).toBe(SpanKind.CLIENT);
  });

  it("span names follow '{op} {target}'", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    expect(findSpan(spanExporter, "invoke_agent omni")!.name).toBe("invoke_agent omni");
    expect(findSpan(spanExporter, "invoke_agent bi")!.name).toBe("invoke_agent bi");
    expect(findSpan(spanExporter, "chat claude-3-5-sonnet")!.name).toBe(
      "chat claude-3-5-sonnet"
    );
    expect(findSpan(spanExporter, "chat claude-3-5-haiku")!.name).toBe(
      "chat claude-3-5-haiku"
    );
    for (const t of findSpans(spanExporter, "execute_tool read_file")) {
      expect(t.name).toBe("execute_tool read_file");
    }
  });

  it("each execute_tool carries the gen_ai.tool.call.id from ITS OWN invocation (parallel calls don't cross-contaminate)", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const ids = findSpans(spanExporter, "execute_tool read_file")
      .map((s) => getAttr(s, "gen_ai.tool.call.id"))
      .sort();
    expect(ids).toEqual(["toolu_1", "toolu_2"]);
  });

  it("required attrs present per op; no gen_ai.agent.id fabricated", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    expect(getAttr(omni, "gen_ai.operation.name")).toBe("invoke_agent");
    // The agent span inherits the real provider from its first child chat
    // run (write-once) — never the framework name "langchain".
    expect(getAttr(omni, "gen_ai.provider.name")).toBe("anthropic");
    expect(getAttr(omni, "gen_ai.agent.name")).toBe("omni");
    expect(getAttr(omni, "gen_ai.agent.id")).toBeUndefined();

    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    expect(getAttr(bi, "gen_ai.operation.name")).toBe("invoke_agent");
    expect(getAttr(bi, "gen_ai.agent.name")).toBe("bi");
    expect(getAttr(bi, "gen_ai.agent.id")).toBeUndefined();

    const chat1 = findSpan(spanExporter, "chat claude-3-5-sonnet")!;
    expect(getAttr(chat1, "gen_ai.operation.name")).toBe("chat");
    expect(getAttr(chat1, "gen_ai.provider.name")).toBe("anthropic");
    expect(getAttr(chat1, "gen_ai.request.model")).toBe("claude-3-5-sonnet");

    for (const tool of findSpans(spanExporter, "execute_tool read_file")) {
      expect(getAttr(tool, "gen_ai.operation.name")).toBe("execute_tool");
      expect(getAttr(tool, "gen_ai.tool.name")).toBe("read_file");
    }
  });

  it("struct.agent.parent_session_id present on the nested subagent, absent on the root", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;

    expect(getAttr(omni, "struct.agent.parent_session_id")).toBeUndefined();
    expect(getAttr(bi, "struct.agent.parent_session_id")).toBeDefined();
    expect(getAttr(bi, "struct.agent.parent_session_id")).toBe(
      getAttr(omni, "gen_ai.conversation.id")
    );
  });

  it("subagent invoke_agent is a DESCENDANT of the root agent span via the parent chain", async () => {
    const { spanExporter } = await driveCanonicalTopology();

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;

    expect(bi.parentSpanContext?.spanId ?? (bi as any).parentSpanId).toBe(
      omni.spanContext().spanId
    );
  });

  it("manual struct.agent()/struct.tool() surface: root and ambient-inheriting nested agent both have no parent_session_id, nested is a descendant", async () => {
    // Ports the Python file's `test_manual_agent_span_required_attrs` /
    // `test_manual_tool_span_required_attrs` coverage plus the nesting
    // invariant, driven through the OTHER half of the shared surface (the
    // manual API, not the LangChain callback handler) so both entry points
    // into the same emission logic are locked.
    //
    // UPDATED (parity fix, R1 grouping model): a nested `struct.agent()`
    // call with no explicit sessionId INHERITS the enclosing agent's
    // ambient session (same id, not a new one) — struct-sdk-python
    // core.py:635-637. `struct.agent.parent_session_id` is a SPAWNED-BY
    // marker stamped only when the enclosing session DIFFERS from this
    // agent's own resolved id (core.py:729-745); an inline nested agent
    // sharing the same session already has its parentage encoded by the
    // OTel span tree, so it must NOT be stamped. This test previously
    // asserted the old TS-only divergent behavior (always-stamp).
    const { sdk, spanExporter } = await setupLangChainOnly();

    await sdk.agent({ name: "root_agent", sessionId: "S-root" }, async () => {
      await sdk.tool({ name: "my_tool" }, async () => "ok");
      await sdk.agent({ name: "nested_agent" }, async () => {
        // nested agent inherits the ambient session by default
      });
    });

    const root = findSpan(spanExporter, "invoke_agent root_agent")!;
    const tool = findSpan(spanExporter, "execute_tool my_tool")!;
    const nested = findSpan(spanExporter, "invoke_agent nested_agent")!;

    expect(getAttr(root, "gen_ai.operation.name")).toBe("invoke_agent");
    expect(getAttr(root, "gen_ai.agent.name")).toBe("root_agent");
    expect(getAttr(root, "gen_ai.agent.id")).toBeUndefined();
    expect(getAttr(root, "struct.agent.parent_session_id")).toBeUndefined();

    expect(getAttr(tool, "gen_ai.operation.name")).toBe("execute_tool");
    expect(getAttr(tool, "gen_ai.tool.name")).toBe("my_tool");
    expect(getAttr(tool, "gen_ai.conversation.id")).toBe("S-root");

    expect(getAttr(nested, "gen_ai.conversation.id")).toBe("S-root");
    expect(getAttr(nested, "struct.agent.parent_session_id")).toBeUndefined();
    expect(nested.parentSpanContext?.spanId ?? (nested as any).parentSpanId).toBe(
      root.spanContext().spanId
    );
  });
});

describe("ContentCaptureMode.None — LangChain path leaks no content", () => {
  it("does NOT propagate the user prompt to the agent span in None mode", async () => {
    const { ContentCaptureMode } = await import("../../src/content-capture.js");
    const { spanExporter } = await setupLangChainOnly({
      captureContent: ContentCaptureMode.None,
    });
    const { getLangchainHandler } = await import(
      "../../src/integrations/langchain.js"
    );
    const h = getLangchainHandler()!;

    h.handleChainStart(
      ser("CompiledStateGraph"),
      { messages: [] },
      "none-run",
      undefined,
      undefined,
      undefined,
      undefined,
      "none_agent"
    );
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[{ _getType: () => "human", content: "private prompt" }]],
      "chat-n",
      "none-run",
      { invocation_params: { model: "claude-3-5-sonnet" } },
      undefined,
      undefined,
      undefined
    );
    h.handleLLMEnd(
      { generations: [[{ message: { content: "ok", response_metadata: {} } }]] } as any,
      "chat-n"
    );
    h.handleChainEnd({}, "none-run");

    const agent = findSpan(spanExporter, "invoke_agent none_agent")!;
    expect(getAttr(agent, "gen_ai.input.messages")).toBeUndefined();
  });
});

describe("Log-event conformance — gen_ai.provider.name, not the deprecated gen_ai.system (C1 parity)", () => {
  // Python's test_otel_conformance.py locks this via TestLogEventProviderKey:
  // every log event the SDK emits must carry gen_ai.provider.name and must
  // NOT carry the deprecated gen_ai.system key (semconv renamed it;
  // struct-sdk-python's C1 fix replaced every emission site). This is
  // genuinely shared surface — the TS SDK also emits gen_ai.*.message /
  // gen_ai.choice log events from both the LangChain callback handler
  // (emitMessageEvents/emitChoiceEvent in langchain-callback.ts) and the
  // native Anthropic emitter (events.ts: emitAnthropicMessageEvents/
  // emitAnthropicChoiceEvent).
  //
  // FIXED (parity C1 follow-up): both emitters now stamp
  // `GEN_AI.PROVIDER_NAME` ("gen_ai.provider.name") on every log event's
  // attributes and no longer set the deprecated `GEN_AI.SYSTEM`
  // ("gen_ai.system") key, mirroring struct-sdk-python exactly (Python emits
  // only gen_ai.provider.name on log events, no back-compat gen_ai.system).
  it("LangChain handler message/choice log events emit gen_ai.provider.name, not gen_ai.system", async () => {
    const { ContentCaptureMode } = await import("../../src/content-capture.js");
    const { sdk } = await setupLangChainOnly({ captureContent: ContentCaptureMode.EventOnly });
    const logExporter = new InMemoryLogRecordExporter();
    sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));

    const { getLangchainHandler } = await import(
      "../../src/integrations/langchain.js"
    );
    const h = getLangchainHandler()!;
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[{ _getType: () => "human", content: "ping" }]],
      "c",
      undefined,
      { invocation_params: { model: "claude-3-5-sonnet" } },
      undefined,
      undefined,
      undefined
    );
    h.handleLLMEnd(
      {
        generations: [[{ message: { content: "pong", response_metadata: {} } }]],
      } as any,
      "c"
    );

    const records = logExporter.getFinishedLogRecords();
    expect(records.length).toBeGreaterThan(0);
    for (const record of records) {
      const attrs = record.attributes;
      // Mirrors struct-sdk-python's langchain.py:_emit_message_events /
      // _emit_choice_event, which stamp only gen_ai.provider.name on log
      // event attributes (no back-compat gen_ai.system).
      expect(attrs["gen_ai.provider.name"]).toBeDefined();
      expect(attrs["gen_ai.system"]).toBeUndefined();
    }
  });
});
