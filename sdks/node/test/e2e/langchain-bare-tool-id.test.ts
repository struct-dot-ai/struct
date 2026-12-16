/**
 * Live-parity mop-up bug #7 (B3-X / B8 in MOPUP-REPORT.md): in BARE
 * integration mode — `struct.init()` + LangChain only, NO
 * `struct.agent()`/`struct.tool()` scope active ANYWHERE — the LangChain
 * callback handler never populated `gen_ai.tool.call.id` on `execute_tool`
 * spans, because the pending-tool-call bridge (`context.ts`'s
 * `pushPendingToolCalls`/`popPendingToolCallId`) is entirely ALS-scoped and
 * silently no-ops when no `AsyncLocalStorage` store exists. Python has no
 * equivalent gap (`_push_pending_tool_calls` self-initializes its
 * contextvar unconditionally).
 *
 * These tests drive the callback handler directly (no real LangGraph
 * runtime needed) — same style as the "subagent inherits the parent
 * conversation id" tests in `langchain-anthropic.test.ts`.
 */
import { AIMessage } from "@langchain/core/messages";
import { describe, expect, it } from "vitest";

import { findSpan, findSpans, getAttr } from "../helpers/span-assertions.js";
import { setupLangChainOnly } from "../helpers/e2e-setup.js";

const ser = (cls: string) =>
  ({ lc: 1, type: "constructor", id: ["langchain", cls] }) as any;

function toolCallsMessage(name: string, id: string): AIMessage {
  return new AIMessage({
    content: "",
    tool_calls: [{ name, args: {}, id, type: "tool_call" }],
    response_metadata: { finish_reason: "tool_calls" },
  });
}

describe("bare-mode gen_ai.tool.call.id autofill (no struct.agent()/struct.tool() anywhere)", () => {
  it("single bare run: chain-start -> chat-start -> llm-end(tool_calls) -> tool-start gets the id", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    // Top-level chain start (no parentRunId) -- mirrors createReactAgent's
    // compiled graph invocation. No struct.agent() anywhere.
    h.handleChainStart(ser("CompiledStateGraph"), {}, "chain-1", undefined, undefined, undefined, undefined, "fanout-agent");
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "llm-1", "chain-1", { invocation_params: { model: "m" } });
    h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("lookup", "toolu_BARE_1") }]] } as any, "llm-1");
    h.handleToolStart(ser("StructuredTool"), "in", "tool-1", "chain-1", undefined, undefined, "lookup");
    h.handleToolEnd("ok", "tool-1");
    h.handleChainEnd({}, "chain-1");

    const toolSpan = findSpan(spanExporter, "execute_tool lookup")!;
    expect(toolSpan).toBeDefined();
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("toolu_BARE_1");
  });

  it("bare top-level NON-agent wrapper chain (raw LCEL RunnableSequence, never promoted to invoke_agent) still autofills descendant tool calls", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    // Top-level chain-start classified as "skipped-chain" (RunnableSequence
    // is in the internal-run-name denylist -- isAgentChain returns false),
    // not "invoke_agent" -- exercises the OTHER top-level branch of
    // handleChainStart's bare-queue init (a graph-less LCEL pipeline, no
    // AgentExecutor/LangGraph at all, e.g. `model.bindTools([...]).pipe(...)`).
    h.handleChainStart({ lc: 1, type: "not_implemented", id: [] } as any, {}, "seq-1", undefined, undefined, undefined, undefined, "RunnableSequence");
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "llm-2", "seq-1", { invocation_params: { model: "m" } });
    h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("search", "toolu_BARE_2") }]] } as any, "llm-2");
    h.handleToolStart(ser("StructuredTool"), "in", "tool-2", "seq-1", undefined, undefined, "search");
    h.handleToolEnd("ok", "tool-2");

    const toolSpan = findSpan(spanExporter, "execute_tool search")!;
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("toolu_BARE_2");
    // Confirms this really is the "skipped chain" (non-agent) branch, not
    // accidentally promoted to its own invoke_agent span.
    expect(findSpans(spanExporter, "invoke_agent").length).toBe(0);
  });

  it("two CONCURRENT bare runs interleaved across real async yields: each tool span gets its OWN id, zero cross-run bleed", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    // A real event-loop tick, not just a microtask -- forces genuine
    // interleaving the same way Promise.all(arr.map(runOne)) does in the
    // live harness (ts-b3.mts), including the worst case where both runs'
    // top-level callbacks fire synchronously back-to-back before either
    // yields once.
    const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

    async function simulateRun(label: string, toolId: string): Promise<void> {
      h.handleChainStart(
        ser("CompiledStateGraph"), {}, `chain-${label}`, undefined,
        undefined, undefined, undefined, `agent-${label}`
      );
      h.handleChatModelStart(
        ser("ChatAnthropic"), [[]], `llm-${label}`, `chain-${label}`,
        { invocation_params: { model: "m" } }
      );
      h.handleLLMEnd(
        { generations: [[{ message: toolCallsMessage("lookup", toolId) }]] } as any,
        `llm-${label}`
      );
      await tick();
      h.handleToolStart(
        ser("StructuredTool"), "in", `tool-${label}`, `chain-${label}`,
        undefined, undefined, "lookup"
      );
      await tick();
      h.handleToolEnd("ok", `tool-${label}`);
      h.handleChainEnd({}, `chain-${label}`);
    }

    // Both simulateRun() calls execute synchronously back-to-back up to
    // their first await (Promise.all evaluates the array eagerly) --
    // exactly mirroring Promise.all(FANOUT.map(runOne)) in the live script.
    await Promise.all([
      simulateRun("a", "toolu_CONCURRENT_A"),
      simulateRun("b", "toolu_CONCURRENT_B"),
    ]);

    const tools = findSpans(spanExporter, "execute_tool lookup");
    expect(tools).toHaveLength(2);
    const ids = tools.map((t) => getAttr(t, "gen_ai.tool.call.id"));
    expect(new Set(ids)).toEqual(new Set(["toolu_CONCURRENT_A", "toolu_CONCURRENT_B"]));
    // Not just "both present somewhere" -- each tool call id must land on
    // the correct span (the one whose chain-start / tool-start pair used
    // that label), not a swapped/duplicated id.
    expect(ids.filter((id) => id === "toolu_CONCURRENT_A")).toHaveLength(1);
    expect(ids.filter((id) => id === "toolu_CONCURRENT_B")).toHaveLength(1);
  });

  it("three CONCURRENT bare runs (mirrors live ts-b3.mts fan-out): no bleed across any pair", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;
    const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

    async function simulateRun(label: string, toolId: string): Promise<void> {
      h.handleChainStart(
        ser("CompiledStateGraph"), {}, `chain3-${label}`, undefined,
        undefined, undefined, undefined, `agent3-${label}`
      );
      await tick();
      h.handleChatModelStart(
        ser("ChatAnthropic"), [[]], `llm3-${label}`, `chain3-${label}`,
        { invocation_params: { model: "m" } }
      );
      await tick();
      h.handleLLMEnd(
        { generations: [[{ message: toolCallsMessage("lookup", toolId) }]] } as any,
        `llm3-${label}`
      );
      await tick();
      h.handleToolStart(
        ser("StructuredTool"), "in", `tool3-${label}`, `chain3-${label}`,
        undefined, undefined, "lookup"
      );
      await tick();
      h.handleToolEnd("ok", `tool3-${label}`);
      h.handleChainEnd({}, `chain3-${label}`);
    }

    await Promise.all([
      simulateRun("x", "toolu_X"),
      simulateRun("y", "toolu_Y"),
      simulateRun("z", "toolu_Z"),
    ]);

    const tools = findSpans(spanExporter, "execute_tool lookup");
    expect(tools).toHaveLength(3);
    const ids = tools.map((t) => getAttr(t, "gen_ai.tool.call.id"));
    expect(new Set(ids)).toEqual(new Set(["toolu_X", "toolu_Y", "toolu_Z"]));
  });

  // Self-audit round 5 (test-masking): the two CONCURRENT tests above always
  // interleave push order == pop order (run A pushes then pops before run B
  // pushes, or A and B both push before either pops but A also pops first) —
  // so a broken shared-queue implementation (every bare root handed the SAME
  // module-level `{}` instead of a genuinely fresh one) would still hand out
  // the correct FIFO-per-name id in every case above, since the push/pop
  // ORDER happens to line up. Mutation-verified by the adversarial
  // self-audit: temporarily making resolveRunOwnership's bare-root case
  // return a shared object instead of `{}` left both tests above GREEN.
  //
  // This test deliberately MISALIGNS push/pop order: run A pushes FIRST, but
  // run B is the one that pops FIRST. A shared FIFO queue keyed by tool name
  // would then hand B run A's id (the front of the shared array), not its
  // own — exposing the bug regardless of timing/ticks.
  it("misaligned bare-run interleaving: run A pushes FIRST but run B pops FIRST — each tool call resolves against its OWN run's queue, not a shared FIFO", async () => {
    const { spanExporter } = await setupLangChainOnly();
    const h = (await import("../../src/integrations/langchain.js")).getLangchainHandler()!;

    // Run A: chain start -> chat start -> LLM end (push toolu_MIS_A).
    h.handleChainStart(ser("CompiledStateGraph"), {}, "chain-mis-A", undefined, undefined, undefined, undefined, "agent-mis-A");
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "llm-mis-A", "chain-mis-A", { invocation_params: { model: "m" } });
    h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("lookup", "toolu_MIS_A") }]] } as any, "llm-mis-A");

    // Run B: chain start -> chat start -> LLM end (push toolu_MIS_B), pushed
    // SECOND (after A).
    h.handleChainStart(ser("CompiledStateGraph"), {}, "chain-mis-B", undefined, undefined, undefined, undefined, "agent-mis-B");
    h.handleChatModelStart(ser("ChatAnthropic"), [[]], "llm-mis-B", "chain-mis-B", { invocation_params: { model: "m" } });
    h.handleLLMEnd({ generations: [[{ message: toolCallsMessage("lookup", "toolu_MIS_B") }]] } as any, "llm-mis-B");

    // B pops FIRST, even though A pushed first.
    h.handleToolStart(ser("StructuredTool"), "in", "tool-mis-B", "chain-mis-B", undefined, undefined, "lookup");
    h.handleToolEnd("ok", "tool-mis-B");
    // A pops SECOND.
    h.handleToolStart(ser("StructuredTool"), "in", "tool-mis-A", "chain-mis-A", undefined, undefined, "lookup");
    h.handleToolEnd("ok", "tool-mis-A");

    const tools = findSpans(spanExporter, "execute_tool lookup");
    expect(tools).toHaveLength(2);
    // Ended in pop order: B first, then A.
    expect(getAttr(tools[0], "gen_ai.tool.call.id")).toBe("toolu_MIS_B");
    expect(getAttr(tools[1], "gen_ai.tool.call.id")).toBe("toolu_MIS_A");
  });
});
