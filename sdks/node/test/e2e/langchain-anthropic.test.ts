/**
 * E2E tests: real @langchain/core classes (BaseChatModel, DynamicTool) with
 * mock responses. Verifies the LangChain patch, double-span prevention, and
 * tool-call-id autofill work against real library code.
 *
 * We do NOT exercise ChatAnthropic's HTTP path here because the newer
 * @anthropic-ai/sdk (bundled by @langchain/anthropic) uses native fetch, which
 * nock cannot intercept. Direct Anthropic patch coverage lives in
 * integrations/anthropic.test.ts using the older http-based SDK version.
 */
import { AIMessage, HumanMessage } from "@langchain/core/messages";
import { BaseCallbackHandler } from "@langchain/core/callbacks/base";
import { DynamicTool } from "@langchain/core/tools";
import { Annotation, END, START, StateGraph } from "@langchain/langgraph";
import { context as otelContext, SpanStatusCode, type Context } from "@opentelemetry/api";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { findSpan, findSpans, getAttr } from "../helpers/span-assertions.js";
import {
  FakeChatAnthropic,
  FakeChatOpenAI,
  setupBoth,
  setupLangChainOnly,
} from "../helpers/e2e-setup.js";

describe("E2E — LangChain patch with real classes", () => {
  afterEach(() => {
    // global setup.ts handles unpatching
  });

  it("streamed turns share a conversation and preserve nested agent parentage", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const { MemorySaver } = await import("@langchain/langgraph");
    const threadId = "test-stream-thread";

    const State = Annotation.Root({ value: Annotation<string> });
    const prompts: string[] = [];

    const inner = new StateGraph(State)
      .addNode("call_model", async (s) => {
        const input = new HumanMessage(s.value);
        prompts.push(input.text);
        const model = new FakeChatAnthropic(new AIMessage({
          content: "synthetic answer",
          response_metadata: { id: `answer-${prompts.length}` },
        }));
        const reply = await model.invoke([input]);
        return { value: reply.text };
      })
      .addEdge(START, "call_model")
      .addEdge("call_model", END)
      .compile({ name: "specialist", checkpointer: false });

    const { tool: makeTool } = await import("@langchain/core/tools");
    const { z } = await import("zod");
    const delegate = makeTool(
      async ({ question }) => {
        const result = await inner.invoke({ value: question }, { runName: "specialist" });
        return result.value;
      },
      {
        name: "delegate",
        description: "Ask the specialist",
        schema: z.object({ question: z.string() }),
      }
    );

    const Conversation = Annotation.Root({
      history: Annotation<string[]>({
        reducer: (a, b) => a.concat(b),
        default: () => [],
      }),
    });

    const outer = new StateGraph(Conversation)
      .addNode("act", async (s) => ({
        history: [await delegate.invoke({ question: s.history.join("\n") })],
      }))
      .addEdge(START, "act")
      .addEdge("act", END)
      .compile({ name: "orchestrator", checkpointer: new MemorySaver() });

    const traceIds = new Set<string>();
    const expectedHistory: string[] = [];

    for (const question of ["First question", "Follow-up question"]) {
      spanExporter.reset();

      const stream = await outer.stream(
        { history: [question] },
        {
          configurable: { thread_id: threadId },
          runName: "orchestrator",
          streamMode: "values",
        }
      );

      let history: string[] = [];
      for await (const chunk of stream) {
        history = chunk.history;
      }

      expect(prompts.at(-1)).toBe([...expectedHistory, question].join("\n"));
      expectedHistory.push(question, "synthetic answer");
      expect(history).toEqual(expectedHistory);

      expect(findSpans(spanExporter, "invoke_agent ")).toHaveLength(2);
      expect(findSpans(spanExporter, "execute_tool ")).toHaveLength(1);
      expect(findSpans(spanExporter, "chat ")).toHaveLength(1);

      const root = findSpan(spanExporter, "invoke_agent orchestrator")!;
      const tool = findSpan(spanExporter, "execute_tool delegate")!;
      const child = findSpan(spanExporter, "invoke_agent specialist")!;
      const chat = findSpan(spanExporter, "chat ")!;

      const parentId = (s: typeof root) =>
        s.parentSpanContext?.spanId ?? (s as any).parentSpanId;

      expect(parentId(root)).toBeUndefined();
      expect(parentId(tool)).toBe(root.spanContext().spanId);
      expect(parentId(child)).toBe(tool.spanContext().spanId);
      expect(parentId(chat)).toBe(child.spanContext().spanId);

      const traceId = root.spanContext().traceId;
      traceIds.add(traceId);

      expect(getAttr(chat, "gen_ai.response.id")).toBe(`answer-${traceIds.size}`);
      for (const span of [root, tool, child, chat]) {
        expect(span.status.code).toBe(SpanStatusCode.OK);
        expect(span.spanContext().traceId).toBe(traceId);
        expect(getAttr(span, "gen_ai.conversation.id")).toBe(threadId);
      }
    }

    expect(prompts).toHaveLength(2);
    expect(traceIds.size).toBe(2);
  });

  it("ChatAnthropic emits a chat span via the LangChain callback path", async () => {
    const { spanExporter } = await setupBoth();

    const response = new AIMessage({
      content: "Hello!",
      usage_metadata: { input_tokens: 10, output_tokens: 5, total_tokens: 15 },
      response_metadata: { finish_reason: "end_turn" },
    });
    const model = new FakeChatAnthropic(response);
    await model.invoke([new HumanMessage("hi")]);

    // The callback emits a chat span with provider=anthropic. In production
    // the direct Anthropic monkey-patch often runs against a different
    // @anthropic-ai/sdk instance than @langchain/anthropic bundles (pnpm
    // hoisting), so we rely on the callback handler as the canonical source.
    const chatSpans = findSpans(spanExporter, "chat ");
    expect(chatSpans.length).toBeGreaterThanOrEqual(1);
    expect(getAttr(chatSpans[0], "gen_ai.provider.name")).toBe("anthropic");
  });

  it("emits LangChain chat span when provider has no direct instrumentor (ChatOpenAI)", async () => {
    const { spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "Hello from GPT!",
      usage_metadata: { input_tokens: 15, output_tokens: 8, total_tokens: 23 },
      response_metadata: { finish_reason: "stop" },
    });
    const model = new FakeChatOpenAI(response);
    await model.invoke([new HumanMessage("hi")]);

    const span = findSpan(spanExporter, "chat gpt-4o");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.operation.name")).toBe("chat");
    expect(getAttr(span!, "gen_ai.provider.name")).toBe("openai");
    expect(getAttr(span!, "gen_ai.request.model")).toBe("gpt-4o");
    expect(getAttr(span!, "gen_ai.request.temperature")).toBe(0.7);
    expect(getAttr(span!, "gen_ai.usage.input_tokens")).toBe(15);
    expect(getAttr(span!, "gen_ai.usage.output_tokens")).toBe(8);
    expect(getAttr(span!, "gen_ai.response.finish_reasons")).toEqual(["stop"]);
  });

  it("gen_ai.response.id prefers the provider id over LangChain's run id, and records the divergent run id under langchain.run.id", async () => {
    const { spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "Hello!",
      id: "run-1234-lc-internal",
      usage_metadata: { input_tokens: 10, output_tokens: 5, total_tokens: 15 },
      response_metadata: { id: "msg_provider999", finish_reason: "end_turn" },
    });
    const model = new FakeChatAnthropic(response);
    await model.invoke([new HumanMessage("hi")]);

    const span = findSpan(spanExporter, "chat ");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.response.id")).toBe("msg_provider999");
    expect(getAttr(span!, "langchain.run.id")).toBe("run-1234-lc-internal");
  });

  it("omits langchain.run.id when the LangChain run id matches the provider id (no divergence)", async () => {
    const { spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "Hello!",
      id: "msg_provider999",
      usage_metadata: { input_tokens: 10, output_tokens: 5, total_tokens: 15 },
      response_metadata: { id: "msg_provider999", finish_reason: "end_turn" },
    });
    const model = new FakeChatAnthropic(response);
    await model.invoke([new HumanMessage("hi")]);

    const span = findSpan(spanExporter, "chat ");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.response.id")).toBe("msg_provider999");
    expect(getAttr(span!, "langchain.run.id")).toBeUndefined();
  });

  it("gen_ai.response.id falls back to LangChain's run id when there is no provider response_metadata.id", async () => {
    const { spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "Hello from GPT!",
      id: "run-only-lc-id",
      usage_metadata: { input_tokens: 15, output_tokens: 8, total_tokens: 23 },
      response_metadata: { finish_reason: "stop" },
    });
    const model = new FakeChatOpenAI(response);
    await model.invoke([new HumanMessage("hi")]);

    const span = findSpan(spanExporter, "chat gpt-4o");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.response.id")).toBe("run-only-lc-id");
    expect(getAttr(span!, "langchain.run.id")).toBeUndefined();
  });

  it("ChatOpenAI with tool_calls populates pending queue and autofills tool span", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "",
      tool_calls: [
        {
          name: "search",
          id: "call_xyz789",
          args: { query: "weather" },
          type: "tool_call",
        },
      ],
      response_metadata: { finish_reason: "tool_calls" },
    });

    await sdk.agent({ name: "outer" }, async () => {
      const model = new FakeChatOpenAI(response);
      await model.invoke([new HumanMessage("what's the weather?")]);

      // Autofill path: the LangChain patch pushed the tool_call_id into the pending queue.
      // Subsequent struct.tool() call should pick it up.
      await sdk.tool({ name: "search" }, async () => ["sunny"]);
    });

    const toolSpan = findSpan(spanExporter, "execute_tool search")!;
    expect(toolSpan).toBeDefined();
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("call_xyz789");
  });

  it("DynamicTool.invoke emits execute_tool span via LangChain patch", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();

    const weatherTool = new DynamicTool({
      name: "weather",
      description: "Get weather for a city",
      func: async (input: string) => `Weather in ${input} is sunny`,
    });

    await sdk.agent({ name: "t", sessionId: "sess-abc" }, async () => {
      await weatherTool.invoke("SF");
    });

    const toolSpan = findSpan(spanExporter, "execute_tool weather");
    expect(toolSpan).toBeDefined();
    // The spec's execute_tool span defines no gen_ai.provider.name.
    expect(getAttr(toolSpan!, "gen_ai.provider.name")).toBeUndefined();
    expect(getAttr(toolSpan!, "gen_ai.conversation.id")).toBe("sess-abc");
  });

  it("pending-queue path sets gen_ai.tool.call.id on downstream struct.tool", async () => {
    // Real flow: the LLM's handleLLMEnd populates the pending queue from
    // AIMessage.tool_calls; a subsequent tool invocation pops the id.
    // This mirrors how LangGraph's createReactAgent calls tools.
    const { sdk, spanExporter } = await setupLangChainOnly();

    const response = new AIMessage({
      content: "",
      tool_calls: [
        { name: "search", id: "call_from_llm", args: { q: "test" }, type: "tool_call" },
      ],
      response_metadata: { finish_reason: "tool_calls" },
    });

    await sdk.agent({ name: "t" }, async () => {
      const model = new FakeChatOpenAI(response);
      await model.invoke([new HumanMessage("search")]);
      await sdk.tool({ name: "search" }, async () => "ok");
    });

    const toolSpan = findSpan(spanExporter, "execute_tool search")!;
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("call_from_llm");
  });

  const ser = (cls: string) =>
    ({ lc: 1, type: "constructor", id: ["langchain", cls] }) as any;

  function toolCallsMessage(name: string, id: string): AIMessage {
    return new AIMessage({
      content: "",
      tool_calls: [{ name, args: {}, id, type: "tool_call" }],
      response_metadata: { finish_reason: "tool_calls" },
    });
  }

  it("subagent inherits the parent conversation id", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const h = getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), { messages: [] }, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleToolStart(ser("StructuredTool"), "in", "t", "p", undefined, { tool_call_id: "x" }, "spawn_bi");
    h.handleChainStart(ser("CompiledStateGraph"), { messages: [] }, "s", "t", undefined, undefined, undefined, "bi");
    h.handleChainEnd({}, "s");
    h.handleToolEnd("ok", "t");
    h.handleChainEnd({}, "p");
    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    expect(getAttr(bi, "gen_ai.conversation.id")).toBe(getAttr(omni, "gen_ai.conversation.id"));
  });

  it("divergent explicit thread_id on a subagent is preserved as struct.agent.thread_id, not a session split", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), { messages: [] }, "p", undefined, undefined, { thread_id: "T-parent" }, undefined, "omni");
    h.handleChainStart(ser("CompiledStateGraph"), { messages: [] }, "s", "p", undefined, { thread_id: "T-child" }, undefined, "bi");
    h.handleChainEnd({}, "s");
    h.handleChainEnd({}, "p");
    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    expect(getAttr(bi, "gen_ai.conversation.id")).toBe("T-parent"); // inherited
    expect(getAttr(bi, "struct.agent.thread_id")).toBe("T-child"); // preserved, non-grouping
  });

  it("orphan chat span gets NO fabricated conversation.id", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "orphan", undefined, { invocation_params: { model: "m" } }, undefined, undefined, undefined);
    h.handleLLMEnd({ generations: [[]] } as any, "orphan");
    const chat = findSpan(spanExporter, "chat m")!;
    expect(getAttr(chat, "gen_ai.conversation.id")).toBeUndefined();
  });

  it.each([
    ["RunnableParallel<raw>", false],
    ["RunnableAssign<parsed,parsing_error>", false],
    ["PydanticToolsParser", false],
    ["ChannelWrite<foo>", false],
    // @langchain/langgraph 0.2.x's createReactAgent internally names its
    // prompt-application step "prompt" (react_agent_executor.js
    // PROMPT_RUNNABLE_NAME) via `.withConfig({ runName: "prompt" })`, invoked
    // as a step INSIDE the "agent" node — so its own metadata.langgraph_node
    // is stamped with the PARENT node's name, not "prompt" itself, and the
    // self-match denylist rule (3) doesn't suppress it. Live-parity found
    // this fires on_chain_start twice per run (once per model turn) and
    // leaks 2 spurious `invoke_agent prompt` spans. See REPORT.md.
    ["prompt", false],
    ["my_custom_pipeline", true], // user-named chain → promoted
  ])("agent detection: %s → agent=%s", async (runName, isAgent) => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart({ lc: 1, type: "not_implemented", id: [] } as any, {}, `r-${runName}`, undefined, undefined, undefined, undefined, runName);
    h.handleChainEnd({}, `r-${runName}`);
    expect(findSpans(spanExporter, `invoke_agent ${runName}`).length).toBe(isAgent ? 1 : 0);
  });

  it("langgraph 0.2.x-style 'prompt' sub-chain (no langgraph_node self-stamp) produces NO invoke_agent span", async () => {
    // Reproduces the exact live-parity shape: a chain-start named "prompt"
    // whose metadata carries the PARENT node's langgraph_node (here
    // "agent"), not its own run name — so the self-match rule can't catch
    // it and only the denylist entry can.
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleChainStart(
      { lc: 1, type: "not_implemented", id: [] } as any,
      {},
      "prompt-run",
      "p",
      undefined,
      { langgraph_node: "agent" },
      undefined,
      "prompt"
    );
    h.handleChainEnd({}, "prompt-run");
    h.handleChainEnd({}, "p");
    expect(findSpans(spanExporter, "invoke_agent prompt").length).toBe(0);
    expect(findSpans(spanExporter, "invoke_agent omni").length).toBe(1);
  });

  it("internal Pregel node (metadata.langgraph_node === runName) is not an agent", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart({ lc: 1, type: "not_implemented", id: [] } as any, {}, "r1", undefined, undefined, { langgraph_node: "call_model_x" }, undefined, "call_model_x");
    h.handleChainEnd({}, "r1");
    expect(findSpans(spanExporter, "invoke_agent call_model_x").length).toBe(0);
  });

  it("subagent with matching langgraph_checkpoint_ns parents under its triggering execute_tool span", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleToolStart(ser("StructuredTool"), "in", "t", "p", undefined, { langgraph_checkpoint_ns: "tools:abc" }, "spawn");
    // Sub-agent fires with parentRunId pointing at the PARENT GRAPH (LangGraph does this), but same checkpoint ns:
    h.handleChainStart(ser("CompiledStateGraph"), {}, "s", "p", undefined, { langgraph_checkpoint_ns: "tools:abc" }, undefined, "bi");
    h.handleChainEnd({}, "s");
    h.handleToolEnd("ok", "t");
    h.handleChainEnd({}, "p");
    const tool = findSpan(spanExporter, "execute_tool spawn")!;
    const bi = findSpan(spanExporter, "invoke_agent bi")!;
    expect(bi.parentSpanContext?.spanId ?? (bi as any).parentSpanId).toBe(tool.spanContext().spanId);
  });

  // Regression coverage for `@langchain/langgraph@0.2.x`'s ToolNode.run()
  // handing every parallel tool_call in one step the IDENTICAL config
  // object (so `langgraph_checkpoint_ns` collides across parallel
  // same-named tool calls) — live-parity found this cross-wires both
  // parallel sub-agents' invoke_agent spans onto ONE execute_tool span,
  // leaving the other tool with zero nested-agent children (a false tree).
  // See COMPLEX-REPORT.md §2/A1. The fix: only re-parent when EXACTLY ONE
  // live tool span is registered for the ns; 0 or 2+ candidates fall back
  // to the normal resolved parent (graph sibling) instead of guessing.
  it("B5 (colliding ns): two parallel same-named tool calls sharing ONE langgraph_checkpoint_ns never cross-wire — both subagents fall back to graph siblings", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    // Both parallel `module_agent` tool calls stamped with the SAME ns —
    // this is exactly what @langchain/langgraph@0.2.x's ToolNode.run() does
    // (shared config object across Promise.all-fanned-out tool_calls).
    h.handleToolStart(ser("StructuredTool"), "in", "t1", "p", undefined, { langgraph_checkpoint_ns: "tools:dup" }, "module_agent");
    h.handleToolStart(ser("StructuredTool"), "in", "t2", "p", undefined, { langgraph_checkpoint_ns: "tools:dup" }, "module_agent");
    // Both sub-agent graphs fire with parentRunId pointing at the parent
    // GRAPH (not either tool) and the SAME colliding ns:
    h.handleChainStart(ser("CompiledStateGraph"), {}, "s1", "p", undefined, { langgraph_checkpoint_ns: "tools:dup" }, undefined, "module_agent");
    h.handleChainStart(ser("CompiledStateGraph"), {}, "s2", "p", undefined, { langgraph_checkpoint_ns: "tools:dup" }, undefined, "module_agent");
    h.handleChainEnd({}, "s1");
    h.handleChainEnd({}, "s2");
    h.handleToolEnd("ok", "t1");
    h.handleToolEnd("ok", "t2");
    h.handleChainEnd({}, "p");

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const tools = findSpans(spanExporter, "execute_tool module_agent");
    const subagents = findSpans(spanExporter, "invoke_agent module_agent");
    expect(tools.length).toBe(2);
    expect(subagents.length).toBe(2);

    const toolSpanIds = new Set(tools.map((t) => t.spanContext().spanId));
    for (const sub of subagents) {
      const parentId = sub.parentSpanContext?.spanId ?? (sub as any).parentSpanId;
      // Never cross-wires onto EITHER tool span:
      expect(toolSpanIds.has(parentId)).toBe(false);
      // Falls back to the graph (honest degradation — sibling of both tools):
      expect(parentId).toBe(omni.spanContext().spanId);
    }
    // Neither execute_tool gained a nested-agent child (no false 2:0 split):
    for (const tool of tools) {
      const toolId = tool.spanContext().spanId;
      const hasChild = subagents.some(
        (s) => (s.parentSpanContext?.spanId ?? (s as any).parentSpanId) === toolId
      );
      expect(hasChild).toBe(false);
    }
  });

  it("B5 (unambiguous): two parallel same-named tool calls with DISTINCT langgraph_checkpoint_ns each pair to their own tool (regression lock)", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleToolStart(ser("StructuredTool"), "in", "t1", "p", undefined, { langgraph_checkpoint_ns: "tools:one" }, "module_agent");
    h.handleToolStart(ser("StructuredTool"), "in", "t2", "p", undefined, { langgraph_checkpoint_ns: "tools:two" }, "module_agent");
    h.handleChainStart(ser("CompiledStateGraph"), {}, "s1", "p", undefined, { langgraph_checkpoint_ns: "tools:one" }, undefined, "module_agent");
    h.handleChainStart(ser("CompiledStateGraph"), {}, "s2", "p", undefined, { langgraph_checkpoint_ns: "tools:two" }, undefined, "module_agent");
    h.handleChainEnd({}, "s1");
    h.handleChainEnd({}, "s2");
    h.handleToolEnd("ok", "t1");
    h.handleToolEnd("ok", "t2");
    h.handleChainEnd({}, "p");

    const tools = findSpans(spanExporter, "execute_tool module_agent");
    const subagents = findSpans(spanExporter, "invoke_agent module_agent");
    expect(tools.length).toBe(2);
    expect(subagents.length).toBe(2);

    // Exactly one subagent nests under exactly one tool span — a true 1:1
    // bijection, no tool left with zero children, no tool with two:
    for (const tool of tools) {
      const toolId = tool.spanContext().spanId;
      const children = subagents.filter(
        (s) => (s.parentSpanContext?.spanId ?? (s as any).parentSpanId) === toolId
      );
      expect(children.length).toBe(1);
    }
  });

  it("B6 (2-level nesting): sub-subagent's invoke_agent is a descendant of the mid agent's, all sharing one conversation id", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    // omni (root) -> bi_agent tool -> bi_agent graph -> sql_planner tool -> sql_planner graph
    h.handleChainStart(ser("CompiledStateGraph"), {}, "omni-run", undefined, undefined, { thread_id: "conv-nested" }, undefined, "omni");
    h.handleToolStart(ser("StructuredTool"), "in", "bi-tool", "omni-run", undefined, { langgraph_checkpoint_ns: "tools:bi" }, "bi_agent");
    h.handleChainStart(ser("CompiledStateGraph"), {}, "bi-run", "omni-run", undefined, { langgraph_checkpoint_ns: "tools:bi" }, undefined, "bi_agent");
    h.handleToolStart(ser("StructuredTool"), "in", "sql-tool", "bi-run", undefined, { langgraph_checkpoint_ns: "tools:sql" }, "sql_planner");
    h.handleChainStart(ser("CompiledStateGraph"), {}, "sql-run", "bi-run", undefined, { langgraph_checkpoint_ns: "tools:sql" }, undefined, "sql_planner");
    h.handleChainEnd({}, "sql-run");
    h.handleToolEnd("ok", "sql-tool");
    h.handleChainEnd({}, "bi-run");
    h.handleToolEnd("ok", "bi-tool");
    h.handleChainEnd({}, "omni-run");

    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    const biTool = findSpan(spanExporter, "execute_tool bi_agent")!;
    const bi = findSpan(spanExporter, "invoke_agent bi_agent")!;
    const sqlTool = findSpan(spanExporter, "execute_tool sql_planner")!;
    const sql = findSpan(spanExporter, "invoke_agent sql_planner")!;

    // Full chain: sql_planner -> sql-tool -> bi_agent -> bi-tool -> omni
    expect(sql.parentSpanContext?.spanId ?? (sql as any).parentSpanId).toBe(sqlTool.spanContext().spanId);
    expect(sqlTool.parentSpanContext?.spanId ?? (sqlTool as any).parentSpanId).toBe(bi.spanContext().spanId);
    expect(bi.parentSpanContext?.spanId ?? (bi as any).parentSpanId).toBe(biTool.spanContext().spanId);
    expect(biTool.parentSpanContext?.spanId ?? (biTool as any).parentSpanId).toBe(omni.spanContext().spanId);

    // All one conversation id, top to bottom of the nest:
    const convId = getAttr(omni, "gen_ai.conversation.id");
    expect(convId).toBe("conv-nested");
    for (const s of [biTool, bi, sqlTool, sql]) {
      expect(getAttr(s, "gen_ai.conversation.id")).toBe(convId);
    }
  });

  it("struct.agent wrap yields a single invoke_agent; children parent under the manual span; manual span not ended by chain end", async () => {
    const { sdk, spanExporter } = await setupBoth();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    await sdk.agent({ name: "omni_agent", sessionId: "S" }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "r", undefined, undefined, undefined, undefined, "omni_agent");
      h.handleChatModelStart(ser("ChatAnthropic"), [[]], "c", "r", { invocation_params: { model: "m" } }, undefined, undefined, undefined);
      h.handleLLMEnd({ generations: [[]] } as any, "c");
      h.handleChainEnd({}, "r");
      // Manual span must still be live here (agent() ends it in its own finally):
      expect(findSpans(spanExporter, "invoke_agent omni_agent").length).toBe(0);
    });
    const agents = findSpans(spanExporter, "invoke_agent omni_agent");
    expect(agents.length).toBe(1); // exactly one, ended by agent(), no twin
    const chat = findSpan(spanExporter, "chat m")!;
    expect(chat.parentSpanContext?.spanId ?? (chat as any).parentSpanId).toBe(agents[0].spanContext().spanId);
    expect(getAttr(chat, "gen_ai.conversation.id")).toBe("S");
  });

  // S4 (round-3 review): the manual-vs-bare pending-tool-call-queue
  // ownership decision must be PINNED once, at the run-tree root, and
  // INHERITED by descendants — never re-derived from the live ALS frame at
  // each callback. A descendant run's own callback can fire in a lost or
  // foreign ALS frame (framework scheduling, LangGraph internals) where
  // re-checking getManualAgentSpan() disagrees with how the run was
  // actually rooted, silently dropping the tool-call id (handleLLMEnd
  // pushes into one queue while handleToolStart pops from the other).
  it("manual queue ownership survives descendant callbacks firing in a lost/foreign ALS frame", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    const { runInFreshContext } = await import("../../src/context.js");

    await sdk.agent({ name: "omni_agent" }, async () => {
      // These calls fire genuinely INSIDE the manual struct.agent() ALS
      // frame -- this is where ownership gets pinned onto run "r" (and
      // inherited onto its child "c").
      h.handleChainStart(ser("CompiledStateGraph"), {}, "r", undefined, undefined, undefined, undefined, "omni_agent");
      h.handleChatModelStart(
        ser("ChatAnthropic"),
        [[]],
        "c",
        "r",
        { invocation_params: { model: "m" } }
      );
    });

    // Everything below fires OUTSIDE sdk.agent()'s runWithContext frame, in
    // a completely separate (foreign) ALS frame where getManualAgentSpan()
    // reads as unset. The OLD (buggy) code re-derives ownership live here
    // and wrongly treats this as bare (with no bare queue to fall back to
    // either, since run "r"/"c" were rooted as manual) -- dropping the id.
    // The fix inherits run "r"'s PINNED manualQueueOwned instead (both "c"
    // and the tool run "t" below parent onto "r", which is still registered
    // -- handleChainEnd was never called on it in this test).
    runInFreshContext(() => {
      h.handleLLMEnd(
        { generations: [[{ message: toolCallsMessage("lookup", "toolu_FRAME_LOST") }]] } as any,
        "c"
      );
      h.handleToolStart(ser("StructuredTool"), "in", "t", "r", undefined, undefined, "lookup");
      h.handleToolEnd("ok", "t");
    });

    const toolSpan = findSpan(spanExporter, "execute_tool lookup")!;
    expect(toolSpan).toBeDefined();
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("toolu_FRAME_LOST");
  });

  // Round-4 review (F2): S4 pinned the `manualQueueOwned` BOOLEAN onto
  // RunState, but the manual branch still pushed/popped the id through the
  // ALS-reading helpers (`pushPendingToolCalls`/`popPendingToolCallId`,
  // context.ts) -- both of which read whatever `pendingToolCalls` object is
  // on the CURRENT ALS store. The test above only proves the boolean
  // survives a lost frame; it never proves the QUEUE OBJECT does, because
  // it places handleLLMEnd (push) and handleToolStart (pop) in the SAME
  // `runInFreshContext` call -- one shared foreign store, so the ALS-scoped
  // push/pop still happen to agree by coincidence. Here the push and the
  // pop fire in TWO SEPARATE `runInFreshContext` calls (two distinct
  // transient stores) -- if ownership were still routed through the
  // ALS-reading helpers, the id would be pushed into frame A's store and
  // looked up in frame B's (empty) store, and lost.
  it("F2: manual tool-call-id queue OBJECT (not just the ownership boolean) survives push/pop in SEPARATE lost/foreign ALS frames", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    const { runInFreshContext } = await import("../../src/context.js");

    await sdk.agent({ name: "omni_agent" }, async () => {
      // Pins ownership + captures the manual queue OBJECT in-frame (this
      // callback runs synchronously inside sdk.agent()'s live ALS scope).
      h.handleChainStart(ser("CompiledStateGraph"), {}, "r2", undefined, undefined, undefined, undefined, "omni_agent");
      h.handleChatModelStart(
        ser("ChatAnthropic"),
        [[]],
        "c2",
        "r2",
        { invocation_params: { model: "m" } }
      );

      // PUSH in foreign frame #1 -- a completely separate transient ALS
      // store from frame #2 below.
      runInFreshContext(() => {
        h.handleLLMEnd(
          { generations: [[{ message: toolCallsMessage("lookup", "toolu_SEPARATE_FRAMES") }]] } as any,
          "c2"
        );
      });

      // POP in foreign frame #2 -- a DIFFERENT transient ALS store than
      // frame #1. If the queue were still ALS-routed, frame #2's store has
      // no pendingToolCalls entry for "lookup" and the id would be lost.
      runInFreshContext(() => {
        h.handleToolStart(ser("StructuredTool"), "in", "t2", "r2", undefined, undefined, "lookup");
        h.handleToolEnd("ok", "t2");
      });

      // A second tool_call, pushed via the same run tree, then consumed by
      // a MANUAL struct.tool() call made IN-FRAME (inside sdk.agent()'s
      // live ALS scope, not a fresh context) -- confirms the RunState-
      // pinned queue and the ALS store's `pendingToolCalls` are the SAME
      // object reference, not a copy: struct.tool()'s autofill (core.ts,
      // via popPendingToolCallId reading the live ALS store) must still see
      // what the LangChain-driven push (this RunState's toolCallQueue)
      // wrote.
      h.handleChatModelStart(
        ser("ChatAnthropic"),
        [[]],
        "c3",
        "r2",
        { invocation_params: { model: "m" } }
      );
      h.handleLLMEnd(
        { generations: [[{ message: toolCallsMessage("manual_call", "toolu_MANUAL_AUTOFILL") }]] } as any,
        "c3"
      );
      await sdk.tool({ name: "manual_call" }, async () => "ok");
    });

    const toolSpan = findSpan(spanExporter, "execute_tool lookup")!;
    expect(toolSpan).toBeDefined();
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("toolu_SEPARATE_FRAMES");

    const manualSpan = findSpan(spanExporter, "execute_tool manual_call")!;
    expect(manualSpan).toBeDefined();
    expect(getAttr(manualSpan, "gen_ai.tool.call.id")).toBe("toolu_MANUAL_AUTOFILL");
  });

  // Self-audit round 5, FIX C: the suppressed-twin branch in
  // handleChainStart read `getSessionId()` with NO fallback — a
  // SESSION-LESS manual `struct.agent()` (no explicit sessionId, no
  // enclosing session) left the suppressed-twin subtree's
  // gen_ai.conversation.id entirely unset. Python's equivalent branch
  // (langchain.py:685-696) falls back to `_resolve_agent_session_id`'s
  // result (metadata thread_id, then ambient session, then a fresh UUID) —
  // `_current_session_id.get(None) or session_id` — so a session-less
  // manual agent still produces a COHERENT, consistent conversation.id for
  // its descendants. Mirror that.
  it("FIX C: session-less manual struct.agent() wrapping a LangChain graph still gives descendants a coherent, consistent conversation.id (python parity)", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    // No sessionId option — core.ts's agent() leaves this session-less
    // (never fabricates its own conversation.id).
    await sdk.agent({ name: "sessionless_agent" }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "sl-chain", undefined, undefined, undefined, undefined, "sessionless_agent");
      h.handleChatModelStart(ser("ChatAnthropic"), [[]], "sl-llm", "sl-chain", { invocation_params: { model: "m" } });
      h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("search", "toolu_SESSIONLESS") }]] } as any, "sl-llm");
      h.handleToolStart(ser("StructuredTool"), "in", "sl-tool", "sl-chain", undefined, undefined, "search");
      h.handleToolEnd("ok", "sl-tool");
    });

    const chat = findSpan(spanExporter, "chat m")!;
    const tool = findSpan(spanExporter, "execute_tool search")!;
    const chatConvId = getAttr(chat, "gen_ai.conversation.id");
    const toolConvId = getAttr(tool, "gen_ai.conversation.id");
    // Before the fix, both would be `undefined`. After the fix, both must
    // be a defined, non-empty, and IDENTICAL value (one coherent session).
    expect(chatConvId).toBeDefined();
    expect(chatConvId).not.toBe("");
    expect(toolConvId).toBe(chatConvId);
  });

  // Self-audit round 5, FIX F: resolveRunOwnership unconditionally
  // inherited the parent run's toolCallQueue OBJECT whenever a parent
  // RunState was resolvable — even when a genuinely NEW manual
  // struct.agent() scope began mid-tree (opened from inside a tool body).
  // LangChain threads that inner graph's chain-start as a CHILD of the
  // outer run tree (its own ambient run propagation sets parentRunId), so
  // it never reaches the top-level `!parentRunId` suppressed-twin branch —
  // the bug was purely in queue-object inheritance.
  it("FIX F: a NESTED manual struct.agent() opened inside a tool body re-captures its OWN queue — no cross-contamination with the outer agent's", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    await sdk.agent({ name: "outer_agent" }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "outer-chain", undefined, undefined, undefined, undefined, "outer_agent");
      h.handleChatModelStart(ser("ChatAnthropic"), [[]], "outer-llm", "outer-chain", { invocation_params: { model: "m" } });
      h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("outer_tool", "toolu_OUTER") }]] } as any, "outer-llm");
      h.handleToolStart(ser("StructuredTool"), "in", "outer-tool-run", "outer-chain", undefined, undefined, "outer_tool");

      // Inside the outer tool's body, a genuinely NEW nested struct.agent()
      // scope starts (its own manualAgentSpan + fresh pendingToolCalls) and
      // drives its own LangChain graph, threaded as a CHILD of
      // "outer-tool-run" (mirrors LangChain's own ambient run-tree
      // propagation into a nested invocation started from a tool body).
      await sdk.agent({ name: "inner_agent" }, async () => {
        h.handleChainStart(ser("CompiledStateGraph"), {}, "inner-chain", "outer-tool-run", undefined, undefined, undefined, "inner_agent");
        h.handleChatModelStart(ser("ChatAnthropic"), [[]], "inner-llm", "inner-chain", { invocation_params: { model: "m" } });
        h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("inner_tool", "toolu_INNER") }]] } as any, "inner-llm");

        // The inner agent's own MANUAL struct.tool() call consumes the id.
        // Its autofill (core.ts's popPendingToolCallId) reads the LIVE ALS
        // store's pendingToolCalls — the INNER agent's own fresh queue. If
        // handleLLMEnd's push just above landed in the wrongly-inherited
        // OUTER queue instead (the pre-fix bug), this pop finds nothing and
        // the span below gets no gen_ai.tool.call.id at all.
        await sdk.tool({ name: "inner_tool" }, async () => "ok");

        h.handleChainEnd({}, "inner-chain");
      });

      h.handleToolEnd("ok", "outer-tool-run");
      h.handleChainEnd({}, "outer-chain");
    });

    // The core repro: before the fix this was `undefined` — "inner_tool"
    // was never pushed onto the OUTER's queue, so popping from the
    // (wrongly) inherited outer queue found nothing.
    const innerTool = findSpan(spanExporter, "execute_tool inner_tool")!;
    expect(innerTool).toBeDefined();
    expect(getAttr(innerTool, "gen_ai.tool.call.id")).toBe("toolu_INNER");

    // Outer's own linkage is unaffected by the nested scope.
    const outerTool = findSpan(spanExporter, "execute_tool outer_tool")!;
    expect(getAttr(outerTool, "gen_ai.tool.call.id")).toBe("toolu_OUTER");
  });

  it("a NESTED manual struct.agent() inside a tool body gives its graph's spans its OWN metadata", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    await sdk.agent({ name: "outer_agent", metadata: { purpose: "outer", tenant_id: "t1" } }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "outer-chain", undefined, undefined, undefined, undefined, "outer_agent");
      h.handleChatModelStart(ser("ChatAnthropic"), [[]], "outer-llm", "outer-chain", { invocation_params: { model: "outer-m" } });
      h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("outer_tool", "toolu_OUTER") }]] } as any, "outer-llm");
      h.handleToolStart(ser("StructuredTool"), "in", "outer-tool-run", "outer-chain", undefined, undefined, "outer_tool");
      // The inner graph is threaded as a CHILD of the outer tool run, so its
      // parent span is the outer tool's, whose metadata is the outer scope's.
      await sdk.agent({ name: "inner_agent", metadata: { purpose: "inner" } }, async () => {
        h.handleChainStart(ser("CompiledStateGraph"), {}, "inner-chain", "outer-tool-run", undefined, undefined, undefined, "inner_graph");
        h.handleChatModelStart(ser("ChatAnthropic"), [[]], "inner-llm", "inner-chain", { invocation_params: { model: "inner-m" } });
        h.handleLLMEnd({ generations: [[{ message: new AIMessage("done") }]] } as any, "inner-llm");
        h.handleChainEnd({}, "inner-chain");
      });
      h.handleToolEnd("ok", "outer-tool-run");
      h.handleChainEnd({}, "outer-chain");
    });

    const purpose = (name: string) => getAttr(findSpan(spanExporter, name)!, "struct.metadata.purpose");
    expect(purpose("chat inner-m")).toBe("inner");
    expect(purpose("invoke_agent inner_graph")).toBe("inner");
    expect(getAttr(findSpan(spanExporter, "chat inner-m")!, "struct.metadata.tenant_id")).toBe("t1");
    expect(purpose("chat outer-m")).toBe("outer");
    expect(purpose("execute_tool outer_tool")).toBe("outer");
  });

  it("a child callback drained in ANOTHER request's agent frame keeps its own run's metadata", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    const { runInFreshContext } = await import("../../src/context.js");

    await sdk.agent({ name: "request_a", metadata: { tenant_id: "tA" } }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "a-chain", undefined, undefined, undefined, undefined, "a_graph");
    });
    // LangChain's background queue drains A's chat callback while an
    // unrelated request's struct.agent() scope is live in the frame.
    await runInFreshContext(() =>
      sdk.agent({ name: "request_x", metadata: { tenant_id: "tX" } }, async () => {
        h.handleChatModelStart(ser("ChatAnthropic"), [[]], "a-llm", "a-chain", { invocation_params: { model: "a-m" } });
        h.handleLLMEnd({ generations: [[{ message: new AIMessage("done") }]] } as any, "a-llm");
      })
    );
    h.handleChainEnd({}, "a-chain");

    expect(getAttr(findSpan(spanExporter, "chat a-m")!, "struct.metadata.tenant_id")).toBe("tA");
  });

  it("a foreign frame, then a scope nested in that foreign one, never supplies the run's metadata", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    const { runInFreshContext } = await import("../../src/context.js");

    await sdk.agent({ name: "request_a", metadata: { tenant_id: "tA" } }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "a-chain", undefined, undefined, undefined, undefined, "a_graph");
    });
    await runInFreshContext(() =>
      sdk.agent({ name: "request_x", metadata: { tenant_id: "tX" } }, async () => {
        // A's skipped chain is drained in X's frame (the queue re-captures X's here)...
        h.handleChainStart(ser("RunnableSequence"), {}, "a-seq", "a-chain", undefined, undefined, undefined, "RunnableSequence");
        // ...and A's chat in a scope nested inside X's.
        await sdk.agent({ name: "request_x_nested", metadata: { tenant_id: "tXnested" } }, async () => {
          h.handleChatModelStart(ser("ChatAnthropic"), [[]], "a-llm", "a-seq", { invocation_params: { model: "a-m" } });
          h.handleLLMEnd({ generations: [[{ message: new AIMessage("done") }]] } as any, "a-llm");
        });
      })
    );
    h.handleChainEnd({}, "a-seq");
    h.handleChainEnd({}, "a-chain");

    expect(getAttr(findSpan(spanExporter, "chat a-m")!, "struct.metadata.tenant_id")).toBe("tA");
  });

  it("a host context that rejects the captured-metadata value preserves the span and parentage", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    // A host context manager's context: accepts OTel's own keys, throws on Struct's.
    const hostile = (inner: Context): Context => ({
      getValue: (key) => inner.getValue(key),
      setValue: (key, value) => {
        if (key.description === "struct.metadata.captured") throw new Error("host context rejects key");
        return hostile(inner.setValue(key, value));
      },
      deleteValue: (key) => hostile(inner.deleteValue(key)),
    });

    await sdk.agent({ name: "host_ctx", metadata: { tenant_id: "t1" } }, async () => {
      h.handleChainStart(ser("CompiledStateGraph"), {}, "hc-chain", undefined, undefined, undefined, undefined, "hc_graph");
      const real = otelContext.active();
      const spy = vi.spyOn(otelContext, "active").mockImplementation(() => hostile(real));
      try {
        expect(() =>
          h.handleChatModelStart(ser("ChatAnthropic"), [[]], "hc-llm", "hc-chain", { invocation_params: { model: "hc-m" } })
        ).not.toThrow();
      } finally {
        spy.mockRestore();
      }
      h.handleLLMEnd({ generations: [[{ message: new AIMessage("done") }]] } as any, "hc-llm");
      h.handleChainEnd({}, "hc-chain");
    });

    const chat = findSpan(spanExporter, "chat hc-m")!;
    expect(chat).toBeDefined();
    const agent = findSpan(spanExporter, "invoke_agent host_ctx")!;
    expect((chat as any).parentSpanContext?.spanId ?? (chat as any).parentSpanId).toBe(agent.spanContext().spanId);
    // Without the captured map, the chat falls back to its Struct parent's metadata.
    expect(getAttr(chat, "struct.metadata.tenant_id")).toBe("t1");
  });

  it("real DynamicTool + StateGraph: an inner struct.agent() in the tool keeps its metadata on the inner graph's chat span", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const State = Annotation.Root({ value: Annotation<string> });
    const model = new FakeChatAnthropic(new AIMessage("done"));
    const innerGraph = new StateGraph(State)
      .addNode("call_model", async (st: { value: string }) => {
        await model.invoke([new HumanMessage(st.value)]);
        return { value: st.value };
      })
      .addEdge(START, "call_model")
      .addEdge("call_model", END)
      .compile();
    const spawn = new DynamicTool({
      name: "spawn_inner",
      description: "Runs the inner agent",
      func: async (input: string) =>
        sdk.agent({ name: "inner_agent", metadata: { purpose: "inner" } }, async () => {
          await innerGraph.invoke({ value: input });
          return "ok";
        }),
    });
    const outerGraph = new StateGraph(State)
      .addNode("act", async (st: { value: string }) => {
        await spawn.invoke(st.value);
        return { value: st.value };
      })
      .addEdge(START, "act")
      .addEdge("act", END)
      .compile();

    await sdk.agent({ name: "outer_agent", metadata: { purpose: "outer", tenant_id: "t1" } }, async () => {
      await outerGraph.invoke({ value: "go" });
    });

    const chat = findSpan(spanExporter, "chat claude-3-5-sonnet-20241022")!;
    expect(chat).toBeDefined();
    expect(getAttr(chat, "struct.metadata.purpose")).toBe("inner");
    expect(getAttr(chat, "struct.metadata.tenant_id")).toBe("t1");
    expect(getAttr(findSpan(spanExporter, "execute_tool spawn_inner")!, "struct.metadata.purpose")).toBe("outer");
  });

  // The handler runs inline (awaitHandlers), so every callback reads the frame
  // of the run that fired it, not whichever request's frame drains LangChain's
  // background queue. Real classes and LangChain's real callback manager.
  describe("callbacks run in the initiating run's frame", () => {
    const State = Annotation.Root({ value: Annotation<string> });
    class SlowChat extends FakeChatAnthropic {
      constructor(private readonly tag: string, private readonly delayMs: number) {
        super(new AIMessage("done"));
      }
      override invocationParams(): Record<string, unknown> {
        return { model: `model-${this.tag}` };
      }
      override async _generate(messages: any[]): Promise<any> {
        await new Promise((r) => setTimeout(r, this.delayMs));
        return super._generate(messages);
      }
    }
    const graphCalling = (model: FakeChatAnthropic) =>
      new StateGraph(State)
        .addNode("call_model", async (st: { value: string }) => {
          await model.invoke([new HumanMessage(st.value)]);
          return { value: st.value };
        })
        .addEdge(START, "call_model")
        .addEdge("call_model", END)
        .compile();
    const traceOf = (span: any) => span.spanContext().traceId;
    // A host handler on LangChain's background queue that is slow to drain, so
    // callbacks queued behind it run in whichever frame is current by then.
    class SlowHostHandler extends BaseCallbackHandler {
      name = "slow_host";
      override awaitHandlers = false;
      async handleChatModelStart(): Promise<void> {
        await new Promise((r) => setTimeout(r, 40));
      }
      async handleChainStart(): Promise<void> {
        await new Promise((r) => setTimeout(r, 40));
      }
    }

    it("concurrent requests each keep their own parent and tenant", async () => {
      const { sdk, spanExporter } = await setupLangChainOnly();
      const { runInFreshContext } = await import("../../src/context.js");
      await Promise.all(
        ["r1", "r2"].map((t) =>
          runInFreshContext(() =>
            sdk.agent({ name: `req-${t}`, metadata: { tenant_id: t } }, async () => {
              await graphCalling(new SlowChat(t, 30)).invoke({ value: t });
            })
          )
        )
      );
      for (const t of ["r1", "r2"]) {
        const chat = findSpan(spanExporter, `chat model-${t}`)!;
        expect(getAttr(chat, "struct.metadata.tenant_id")).toBe(t);
        expect(traceOf(chat)).toBe(traceOf(findSpan(spanExporter, `invoke_agent req-${t}`)!));
      }
    });

    it("an outer chat running beside a nested agent's branch keeps the outer metadata", async () => {
      const { sdk, spanExporter } = await setupLangChainOnly();
      const nestedGraph = graphCalling(new SlowChat("nested", 30));
      const spawn = new DynamicTool({
        name: "spawn_nested",
        description: "Runs the nested agent",
        func: async (input: string) =>
          sdk.agent({ name: "nested_agent", metadata: { purpose: "nested" } }, async () => {
            await nestedGraph.invoke({ value: input });
            return "ok";
          }),
      });
      const outerModel = new SlowChat("outer", 5);
      const graph = new StateGraph(State)
        .addNode("act", async (st: { value: string }) => {
          await Promise.all([spawn.invoke(st.value), outerModel.invoke([new HumanMessage(st.value)])]);
          return { value: st.value };
        })
        .addEdge(START, "act")
        .addEdge("act", END)
        .compile();

      await sdk.agent({ name: "outer_agent", metadata: { purpose: "outer", tenant_id: "t1" } }, async () => {
        await graph.invoke({ value: "go" }, { callbacks: [new SlowHostHandler()] });
      });

      expect(getAttr(findSpan(spanExporter, "chat model-outer")!, "struct.metadata.purpose")).toBe("outer");
      const nestedChat = findSpan(spanExporter, "chat model-nested")!;
      expect(getAttr(nestedChat, "struct.metadata.purpose")).toBe("nested");
      expect(getAttr(nestedChat, "struct.metadata.tenant_id")).toBe("t1");
    });

    it("a struct.agent() inside a tool of a tree with no enclosing agent gives its graph its metadata", async () => {
      const { sdk, spanExporter } = await setupLangChainOnly();
      const innerGraph = graphCalling(new SlowChat("inner", 1));
      const spawn = new DynamicTool({
        name: "spawn_inner",
        description: "Runs the inner agent",
        func: async (input: string) =>
          sdk.agent({ name: "inner_agent", metadata: { tenant_id: "tInner" } }, async () => {
            await innerGraph.invoke({ value: input });
            return "ok";
          }),
      });
      const outerGraph = new StateGraph(State)
        .addNode("act", async (st: { value: string }) => {
          await spawn.invoke(st.value);
          return { value: st.value };
        })
        .addEdge(START, "act")
        .addEdge("act", END)
        .compile();

      await outerGraph.invoke({ value: "go" });

      expect(getAttr(findSpan(spanExporter, "chat model-inner")!, "struct.metadata.tenant_id")).toBe("tInner");
    });
  });

  // 0.3.14: the twin-suppression gate in handleChainStart used to be
  // `if (!parentRunId)` — it only caught a manual struct.agent() wrapping a
  // GENUINELY top-level chain. A common composition,
  // `sdk.agent(() => sequence.invoke(...))` where `sequence` is a
  // `RunnableSequence` (e.g. `prompt | graph`, or any skipped chain wrapping
  // the real graph), defeated it: the sequence fires top-level (no
  // parentRunId) and is correctly recorded as a `skipped-chain` whose
  // `effectiveParentSpan` resolves to the manual span — but the REAL graph
  // underneath it fires WITH a parentRunId (the sequence's), so the old
  // `!parentRunId` check was false and the graph fell through to a REAL
  // `invoke_agent`, double-emitting alongside the manual span. Adversarial
  // RED: revert the fix (`if (manual && parentSpan === manual)` back to
  // `if (!parentRunId) { const manual = ...; if (manual) {...} }`) and this
  // test fails with TWO `invoke_agent` spans instead of one.
  it("0.3.14: RunnableSequence wrapping the real graph under a manual struct.agent() is suppressed as a twin too, not just a genuinely top-level chain", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    await sdk.agent({ name: "wrapped_agent", sessionId: "S-seq" }, async () => {
      // RunnableSequence fires as a TOP-LEVEL chain start (no parentRunId)
      // — isAgentChain denylists "RunnableSequence" (INTERNAL_RUN_NAMES),
      // so it's recorded as a skipped-chain, not promoted to its own
      // invoke_agent.
      h.handleChainStart(
        ser("RunnableSequence"),
        {},
        "seq-run",
        undefined,
        undefined,
        undefined,
        undefined,
        "RunnableSequence"
      );

      // The REAL graph fires next, with parentRunId POINTING AT THE
      // SEQUENCE — not top-level anymore. Before the fix, this reached the
      // real-agent-creation path and emitted a SECOND invoke_agent span.
      h.handleChainStart(
        ser("CompiledStateGraph"),
        {},
        "graph-run",
        "seq-run",
        undefined,
        undefined,
        undefined,
        "wrapped_agent"
      );

      h.handleChatModelStart(
        ser("ChatAnthropic"),
        [[]],
        "chat-run",
        "graph-run",
        { invocation_params: { model: "m" } }
      );
      h.handleLLMEnd({ generations: [[]] } as any, "chat-run");

      h.handleChainEnd({}, "graph-run");
      h.handleChainEnd({}, "seq-run");
    });

    // Exactly ONE invoke_agent span — the manual one. No twin from the graph.
    const agentSpans = findSpans(spanExporter, "invoke_agent ");
    expect(agentSpans.length).toBe(1);
    expect(agentSpans[0].name).toBe("invoke_agent wrapped_agent");

    // The chat still parents correctly under the manual span, through both
    // skipped layers (the sequence, then the suppressed graph twin).
    const chat = findSpan(spanExporter, "chat m")!;
    expect(chat.parentSpanContext?.spanId ?? (chat as any).parentSpanId).toBe(
      agentSpans[0].spanContext().spanId
    );
    expect(getAttr(chat, "gen_ai.conversation.id")).toBe("S-seq");
  });

  // Regression guard for the 0.3.14 generalization above: a GENUINE nested
  // sub-agent (agent -> tool -> sub-agent) must NOT be swept up by the
  // broadened check. Its parentRunId points at a REAL execute_tool span, so
  // `resolveParent` resolves its effective parent to that tool span, never
  // the manual span — `parentSpan !== manual`, so it must still emit its
  // own invoke_agent. This must stay green across the fix (no over-suppression).
  it("regression guard: a genuine sub-agent spawned from a tool under a manual struct.agent() still emits its own invoke_agent (not over-suppressed)", async () => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    await sdk.agent({ name: "outer_agent", sessionId: "S-nested" }, async () => {
      h.handleChainStart(
        ser("CompiledStateGraph"),
        {},
        "outer-graph",
        undefined,
        undefined,
        undefined,
        undefined,
        "outer_agent"
      );
      h.handleToolStart(
        ser("StructuredTool"),
        "in",
        "outer-tool",
        "outer-graph",
        undefined,
        undefined,
        "spawn_subagent"
      );
      // A REAL sub-agent graph, parented on the TOOL run — its effective
      // parent is the tool's OWN span, never the manual span.
      h.handleChainStart(
        ser("CompiledStateGraph"),
        {},
        "sub-graph",
        "outer-tool",
        undefined,
        undefined,
        undefined,
        "sub_agent"
      );
      h.handleChainEnd({}, "sub-graph");
      h.handleToolEnd("ok", "outer-tool");
      h.handleChainEnd({}, "outer-graph");
    });

    // Two invoke_agent spans total: the manual one (outer_agent, ended by
    // sdk.agent() itself) and the sub-agent's OWN — NOT suppressed.
    const agentSpans = findSpans(spanExporter, "invoke_agent ");
    expect(agentSpans.length).toBe(2);
    const outer = agentSpans.find((s) => s.name === "invoke_agent outer_agent");
    const sub = agentSpans.find((s) => s.name === "invoke_agent sub_agent");
    expect(outer).toBeDefined();
    expect(sub).toBeDefined();

    const toolSpan = findSpan(spanExporter, "execute_tool spawn_subagent")!;
    expect(sub!.parentSpanContext?.spanId ?? (sub as any).parentSpanId).toBe(
      toolSpan.spanContext().spanId
    );
  });

  it("parallel tools keep distinct per-invocation ids (metadata beats the shared queue)", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    for (const cid of ["toolu_A", "toolu_B"]) {
      h.handleToolStart(ser("StructuredTool"), "in", `t-${cid}`, "p", undefined, { tool_call_id: cid }, "read_module_file");
      h.handleToolEnd("res", `t-${cid}`);
    }
    const ids = findSpans(spanExporter, "execute_tool read_module_file")
      .map((s) => getAttr(s, "gen_ai.tool.call.id")).sort();
    expect(ids).toEqual(["toolu_A", "toolu_B"]);
  });

  it("forced tool_choice (structured output) is NOT queued as a pending tool call and marks output.type=json", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const { popPendingToolCallId } = await import("../../src/context.js");
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "c", "p",
      { invocation_params: { model: "m", tool_choice: { type: "tool", name: "ExtractSchema" } } },
      undefined, undefined, undefined);
    h.handleLLMEnd({ generations: [[{ message: { tool_calls: [{ name: "ExtractSchema", id: "toolu_forced" }] } }]] } as any, "c");
    expect(popPendingToolCallId("ExtractSchema")).toBeUndefined(); // never queued
    expect(getAttr(findSpan(spanExporter, "chat m")!, "gen_ai.output.type")).toBe("json");
  });

  it("user prompt propagates to the nearest AGENT span, not a tool span", async () => {
    const { spanExporter } = await setupLangChainOnly({
      captureContent: ContentCaptureMode.SpanOnly,
    });
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChainStart(ser("CompiledStateGraph"), {}, "p", undefined, undefined, undefined, undefined, "omni");
    h.handleToolStart(ser("StructuredTool"), "in", "t", "p", undefined, undefined, "lookup");
    // A chat fired from INSIDE the tool body (parentRunId = tool run):
    h.handleChatModelStart(ser("ChatAnthropic"), [[{ _getType: () => "human", content: "q?" }]] as any, "c", "t", { invocation_params: { model: "m" } }, undefined, undefined, undefined);
    h.handleLLMEnd({ generations: [[]] } as any, "c");
    h.handleToolEnd("r", "t");
    h.handleChainEnd({}, "p");
    const tool = findSpan(spanExporter, "execute_tool lookup")!;
    const omni = findSpan(spanExporter, "invoke_agent omni")!;
    expect(getAttr(tool, "gen_ai.input.messages")).toBeUndefined();
    expect(getAttr(omni, "gen_ai.input.messages")).toBeDefined();
  });

  it("does not stamp gen_ai.request.top_k when ChatAnthropic's topK sentinel (-1, unset) is forwarded", async () => {
    // @langchain/anthropic (dist/chat_models.js) defaults topK/topP to -1
    // meaning "not set by the caller" and always includes them in
    // invocationParams as top_k/top_p — unlike Python's ChatAnthropic, which
    // never forwards top_k unless genuinely set. Live-parity found TS
    // stamping gen_ai.request.top_k = -1 on every chat span. See REPORT.md.
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[]],
      "c-unset",
      undefined,
      { invocation_params: { model: "m", top_k: -1 } }
    );
    h.handleLLMEnd({ generations: [[]] } as any, "c-unset");
    const chat = findSpan(spanExporter, "chat m")!;
    expect(getAttr(chat, "gen_ai.request.top_k")).toBeUndefined();
  });

  it("still stamps gen_ai.request.top_k when a real (non-sentinel) value is set", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[]],
      "c-set",
      undefined,
      { invocation_params: { model: "m", top_k: 5 } }
    );
    h.handleLLMEnd({ generations: [[]] } as any, "c-set");
    const chat = findSpan(spanExporter, "chat m")!;
    expect(getAttr(chat, "gen_ai.request.top_k")).toBe(5);
  });

  it("does not stamp gen_ai.request.top_p when ChatAnthropic's topP sentinel (-1, unset) is forwarded", async () => {
    // Same -1-means-unset convention applies to topP (dist/chat_models.js:
    // `topP = -1`, always forwarded as top_p). Guarded the same way as
    // top_k so a real top_p value still comes through.
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    h.handleChatModelStart(
      ser("ChatAnthropic"),
      [[]],
      "c-topp-unset",
      undefined,
      { invocation_params: { model: "m", top_p: -1 } }
    );
    h.handleLLMEnd({ generations: [[]] } as any, "c-topp-unset");
    const chat = findSpan(spanExporter, "chat m")!;
    expect(getAttr(chat, "gen_ai.request.top_p")).toBeUndefined();
  });
});

describe("Chat-suppression handshake — BaseChatModel owns the ALS suppression scope", () => {
  it("BaseChatModel.generate executes _generate inside the suppression scope", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    let observed: boolean | undefined;
    class Probe extends FakeChatAnthropic {
      async _generate(...args: any[]) {
        observed = isGenAiSuppressed();
        return super._generate(...args);
      }
    }
    await new Probe(new AIMessage({ content: "hi" })).invoke("hi");
    expect(observed).toBe(true);
    // Scope ended with the call — suppression must not leak past invoke().
    expect(isGenAiSuppressed()).toBe(false);
  });

  it("BaseChatModel.stream executes _streamResponseChunks inside the suppression scope", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    let observed: boolean | undefined;
    class StreamingProbe extends FakeChatAnthropic {
      async *_streamResponseChunks(..._args: any[]): AsyncGenerator<any> {
        observed = isGenAiSuppressed();
        yield {
          message: new AIMessage({ content: "hi" }),
          text: "hi",
        };
      }
    }
    const probe = new StreamingProbe(new AIMessage({ content: "hi" }));
    const stream = await probe.stream("hi");
    for await (const _chunk of stream) {
      // drain — the provider call happens lazily on first pull.
    }
    expect(observed).toBe(true);
    expect(isGenAiSuppressed()).toBe(false);
  });

  it("two concurrent generate() calls each observe suppression without interference (ALS parallel-safety)", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    const observations: boolean[] = [];

    class Probe extends FakeChatAnthropic {
      async _generate(...args: any[]) {
        // Yield the microtask queue so both calls are in-flight together.
        await new Promise((resolve) => setTimeout(resolve, 0));
        observations.push(isGenAiSuppressed());
        return super._generate(...args);
      }
    }

    const a = new Probe(new AIMessage({ content: "a" }));
    const b = new Probe(new AIMessage({ content: "b" }));

    await Promise.all([a.invoke("hi"), b.invoke("hi")]);

    expect(observations).toEqual([true, true]);
    expect(isGenAiSuppressed()).toBe(false);
  });
});

describe("Chat-suppression scope must not leak into graph/tool runs (shadowed stream)", () => {
  // Regression test for the Critical finding on commit 7ddab94c7: the prior
  // implementation wrapped `Runnable.prototype.stream` directly. Runnable is
  // the base of chains, tools, AND compiled LangGraph graphs — and
  // `CompiledStateGraph.invoke()` (via `Pregel.invoke()`) delegates
  // internally to `.stream()`. So the old suppression window covered entire
  // graph runs, not just one LLM call. A direct @anthropic-ai/sdk call made
  // from inside a tool/node body during `graph.stream()` or `graph.invoke()`
  // would incorrectly observe `isGenAiSuppressed() === true` and silently
  // drop its chat span.
  //
  // The fix shadows `stream` on `BaseChatModel.prototype` (an OWN property
  // that wraps the inherited `Runnable.prototype.stream`) instead of
  // touching `Runnable.prototype` itself. Chat-model subclasses hit the
  // shadow and get the suppression scope; plain Runnables/graphs fall
  // through to the untouched Runnable method and see no suppression at all.
  function buildGraph(probe: () => void) {
    const State = Annotation.Root({
      value: Annotation<string>,
    });
    return new StateGraph(State)
      .addNode("tool_node", async (s: { value: string }) => {
        probe();
        return { value: s.value };
      })
      .addEdge(START, "tool_node")
      .addEdge("tool_node", END)
      .compile();
  }

  it("graph.stream(...) (drained) does not suppress the tool/node body", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    let observed: boolean | undefined;

    const graph = buildGraph(() => {
      observed = isGenAiSuppressed();
    });

    const stream = await graph.stream({ value: "start" });
    for await (const _chunk of stream) {
      // drain
    }

    expect(observed).toBe(false);
  });

  it("graph.invoke(...) does not suppress the tool/node body", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    let observed: boolean | undefined;

    const graph = buildGraph(() => {
      observed = isGenAiSuppressed();
    });

    await graph.invoke({ value: "start" });

    expect(observed).toBe(false);
  });

  it("chat-model suppression still applies inside _generate/_streamResponseChunks (control)", async () => {
    await setupLangChainOnly();
    const { isGenAiSuppressed } = await import("../../src/context.js");
    let generateObserved: boolean | undefined;
    let streamObserved: boolean | undefined;

    class GenerateProbe extends FakeChatAnthropic {
      async _generate(...args: any[]) {
        generateObserved = isGenAiSuppressed();
        return super._generate(...args);
      }
    }
    await new GenerateProbe(new AIMessage({ content: "hi" })).invoke("hi");
    expect(generateObserved).toBe(true);

    class StreamProbe extends FakeChatAnthropic {
      async *_streamResponseChunks(..._args: any[]): AsyncGenerator<any> {
        streamObserved = isGenAiSuppressed();
        yield { message: new AIMessage({ content: "hi" }), text: "hi" };
      }
    }
    const stream = await new StreamProbe(new AIMessage({ content: "hi" })).stream("hi");
    for await (const _chunk of stream) {
      // drain
    }
    expect(streamObserved).toBe(true);
  });

  it("BaseChatModel.prototype.stream is an own shadow while patched, and inheritance is restored after unpatch()", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { Runnable } = await import("@langchain/core/runnables");

    await setupLangChainOnly();
    expect(
      Object.prototype.hasOwnProperty.call(BaseChatModel.prototype, "stream")
    ).toBe(true);
    expect(BaseChatModel.prototype.stream).not.toBe(Runnable.prototype.stream);

    const { unpatch } = await import("../../src/integrations/langchain.js");
    await unpatch();

    expect(
      Object.prototype.hasOwnProperty.call(BaseChatModel.prototype, "stream")
    ).toBe(false);
    expect(BaseChatModel.prototype.stream).toBe(Runnable.prototype.stream);
  });

  it("struct handler not duplicated when user passes it in the local callbacks list", async () => {
    await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");
    const h = getLangchainHandler()!;
    const cm = CallbackManager.configure(undefined, [h]) as unknown as { handlers: Array<{ name?: string }> };
    expect(cm.handlers.filter((x) => x?.name === "struct").length).toBe(1);
  });

  // S5 (round-3 review): dedup must be by IDENTITY against our own handler
  // instance, not by `name === "struct"` -- and must also cover a LOCAL
  // value shaped like a BaseCallbackManager instance (`.handlers`/
  // `.addHandler`/`.removeHandler`), not just a plain array.
  const serS5 = (cls: string) =>
    ({ lc: 1, type: "constructor", id: ["langchain", cls] }) as any;

  it("S5: same handler instance passed as BOTH inheritable and local (array form) fires exactly once", async () => {
    await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");
    const h = getLangchainHandler()!;

    const cm = CallbackManager.configure([h], [h]) as unknown as {
      handlers: unknown[];
      handleChainStart: (...a: any[]) => Promise<unknown>;
    };
    expect(cm.handlers.filter((x) => x === h).length).toBe(1);

    const spy = vi.spyOn(h, "handleChainStart");
    await cm.handleChainStart(
      serS5("CompiledStateGraph"),
      {},
      "s5-array-run",
      undefined,
      undefined,
      undefined,
      "s5_array_agent"
    );
    expect(spy).toHaveBeenCalledTimes(1);
  });

  it("S5: same handler instance passed as BOTH inheritable (array) and local (BaseCallbackManager instance) fires exactly once", async () => {
    await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");
    const h = getLangchainHandler()!;

    // A pre-existing BaseCallbackManager instance that already has our exact
    // handler wired in locally, entirely outside our patch -- exactly the
    // "manager form" duplication hazard S5 guards against.
    const localMgr = new CallbackManager();
    localMgr.addHandler(h, false);

    const cm = CallbackManager.configure([h], localMgr) as unknown as {
      handlers: unknown[];
      handleChainStart: (...a: any[]) => Promise<unknown>;
    };
    expect(cm.handlers.filter((x) => x === h).length).toBe(1);

    const spy = vi.spyOn(h, "handleChainStart");
    await cm.handleChainStart(
      serS5("CompiledStateGraph"),
      {},
      "s5-mgr-run",
      undefined,
      undefined,
      undefined,
      "s5_mgr_agent"
    );
    expect(spy).toHaveBeenCalledTimes(1);
  });

  it("a foreign handler literally named 'struct' (not our instance) passed locally is NOT stripped", async () => {
    await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");
    const h = getLangchainHandler()!;
    const foreign = { name: "struct" } as any;

    const cm = CallbackManager.configure(undefined, [foreign]) as unknown as {
      handlers: unknown[];
    };
    // Our own handler still gets injected as inheritable...
    expect(cm.handlers.some((x) => x === h)).toBe(true);
    // ...and the foreign "struct"-named handler survives untouched (identity, not name).
    expect(cm.handlers.some((x) => x === foreign)).toBe(true);
  });

  // Self-audit round 5, FIX D: resolveConfigureHandlerArgs (via
  // injectHandler) calls `mgr.addHandler(handler, true)` on a caller-supplied
  // "inheritable" value shaped like a BaseCallbackManager instance — an
  // operation ADDED by our S5 configure-wrap, not something vanilla
  // LangChain's own configure()/`_configureSync` ever calls on that exact
  // object (verbose/tracing off, as in this test). A hostile/broken
  // `addHandler` must not turn a successful `CallbackManager.configure(...)`
  // call into a thrown exception.
  it("FIX D: a callback manager whose addHandler throws does not break CallbackManager.configure — degrades to the customer's unmodified args", async () => {
    await setupLangChainOnly();
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");

    const hostileInheritable = new CallbackManager();
    hostileInheritable.addHandler = () => {
      throw new Error("boom: addHandler throws");
    };

    let thrown: unknown;
    let cm: unknown;
    try {
      cm = CallbackManager.configure(hostileInheritable as any, undefined);
    } catch (e) {
      thrown = e;
    }
    expect(thrown).toBeUndefined();
    expect(cm).toBeDefined();
  });

  // Review round 6 (F3): resolveConfigureHandlerArgs's "present on both
  // sides already" fallback (langchain.ts) called `mgr.removeHandler(handler)`
  // on `local` even when `inheritable` and `local` were the EXACT SAME
  // manager instance (aliased — a caller passing one manager object as both
  // configure() args). That single object has only one `.handlers` array and
  // one `.inheritableHandlers` array, so `removeHandler` stripped our handler
  // from BOTH at once, on the ONE shared object — struct fired ZERO times
  // instead of once. Sibling of the S5 dedup tests above (which cover
  // DISTINCT manager/array combinations), but for the aliased-same-instance
  // case specifically.
  it("F3: the SAME manager instance (with our handler already wired in) passed as BOTH inheritable and local fires exactly once", async () => {
    await setupLangChainOnly();
    const { getLangchainHandler } = await import("../../src/integrations/langchain.js");
    const { CallbackManager } = await import("@langchain/core/callbacks/manager");
    const h = getLangchainHandler()!;

    // A single manager instance, with our handler added inheritably — so it
    // is present in BOTH `.handlers` and `.inheritableHandlers` on this ONE
    // object — then passed BY REFERENCE as both configure() parameters.
    const sharedMgr = new CallbackManager();
    sharedMgr.addHandler(h, true);

    const cm = CallbackManager.configure(sharedMgr, sharedMgr) as unknown as {
      handlers: unknown[];
      handleChainStart: (...a: any[]) => Promise<unknown>;
    };
    expect(cm.handlers.filter((x) => x === h).length).toBe(1);

    const spy = vi.spyOn(h, "handleChainStart");
    await cm.handleChainStart(
      serS5("CompiledStateGraph"),
      {},
      "f3-aliased-mgr-run",
      undefined,
      undefined,
      undefined,
      "f3_aliased_agent"
    );
    expect(spy).toHaveBeenCalledTimes(1);
  });
});
