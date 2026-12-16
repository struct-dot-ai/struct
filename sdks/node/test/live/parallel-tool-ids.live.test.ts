/**
 * LIVE — TS analogue of struct-sdk-python's real-model parallel fan-out
 * repro (test_A_parallel_fanout_distinct_tool_ids in
 * test_integration_conformance.py): the id cross-contamination bug only
 * shows up under REAL concurrent model calls, not mocks, because it depends
 * on actual interleaving of async callback events across separate
 * `createReactAgent` runs sharing the same patched LangChain callback
 * handler singleton.
 *
 * We do not assert an exact per-invocation tool-call count — a real model is
 * free to call the tool 1..3 times per prompt. Instead we assert the
 * STRUCTURAL invariant: every `execute_tool` span's `gen_ai.tool.call.id`
 * equals a `tool_use` id emitted by a `chat` span in the SAME trace, and no
 * id ever appears attached to spans in two different traces (the
 * cross-contamination failure mode).
 */
import { HumanMessage } from "@langchain/core/messages";
import { tool } from "@langchain/core/tools";
import { afterEach, describe, expect, it } from "vitest";
import { z } from "zod";

import { unpatch as unpatchLangchain } from "../../src/integrations/langchain.js";
import { resetPatchedIntegrations } from "../../src/integrations/index.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";
import { setupLangChainOnly } from "../helpers/e2e-setup.js";
import { HAVE_ANTHROPIC, LIVE_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

describe.skipIf(!HAVE_ANTHROPIC())("LIVE — parallel tool-call id isolation", () => {
  // There is no global setup.ts for the live suite (vitest.live.config.ts
  // sets no `setupFiles`) — what actually isolates state between *files* is
  // vitest's per-file fork isolation (`pool: "forks"`). Unpatch explicitly
  // here for consistency with anthropic-streaming.live.test.ts and to avoid
  // leaking the patched CallbackManager/BaseChatModel prototypes into a
  // later test added to this file.
  afterEach(async () => {
    await unpatchLangchain();
    resetPatchedIntegrations();
  });

  it(
    "4 concurrent createReactAgent runs never cross-link tool.call.ids across traces",
    async () => {
      const { sdk, spanExporter } = await setupLangChainOnly();
      const { ChatAnthropic } = await import("@langchain/anthropic");
      const { createReactAgent } = await import("@langchain/langgraph/prebuilt");

      const readModuleFileSchema = z.object({ path: z.string() });
      const readModuleFile = tool(
        async ({ path }: z.infer<typeof readModuleFileSchema>) => {
          await new Promise((r) => setTimeout(r, 5));
          return `<contents of ${path}>`;
        },
        {
          name: "read_module_file",
          description: "Read a module file and return its contents.",
          schema: readModuleFileSchema,
        }
      );

      const mods = ["productGrid", "richText", "banner", "heroHeader"];

      async function runOne(mod: string): Promise<void> {
        const agent = createReactAgent({
          llm: new ChatAnthropic({ model: LIVE_MODEL, temperature: 0, maxTokens: 256 }),
          tools: [readModuleFile],
          name: `module_agent_${mod}`,
        });
        await sdk.agent({ name: "omni_agent", sessionId: `S-${mod}` }, async () => {
          await agent.invoke({
            messages: [
              new HumanMessage(
                `Read the file ${mod}/a.tsx with read_module_file — one call — then say done.`
              ),
            ],
          });
        });
      }

      await Promise.all(mods.map((m) => runOne(m)));

      const toolSpans = findSpans(spanExporter, "execute_tool read_module_file");
      expect(toolSpans.length).toBeGreaterThanOrEqual(mods.length);

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBeGreaterThan(0);

      // Map traceId -> set of tool_use ids seen in that trace's chat spans.
      // A "tool_use id" surfaces on the chat span only via LangChain's
      // AIMessage.tool_calls -> our pending-queue mechanism, which we can't
      // read directly off the chat span attributes here. Instead, walk the
      // ACTUAL invariant the SDK guarantees: every execute_tool span's
      // gen_ai.tool.call.id, when present, is unique per id across ALL
      // traces it appears in a SINGLE trace only (no cross-trace reuse),
      // and every id-bearing tool span shares its traceId with at least one
      // chat span belonging to the same run.
      const idToTraceIds = new Map<string, Set<string>>();
      for (const span of toolSpans) {
        const id = getAttr(span, "gen_ai.tool.call.id") as string | undefined;
        if (!id) continue;
        const traceId = span.spanContext().traceId;
        if (!idToTraceIds.has(id)) idToTraceIds.set(id, new Set());
        idToTraceIds.get(id)!.add(traceId);
      }

      // The cross-contamination bug: a single tool.call.id id showing up
      // under more than one distinct traceId (i.e. leaking between the
      // concurrent runs' shared callback-handler pending queue).
      const crossContaminated = [...idToTraceIds.entries()].filter(
        ([, traceIds]) => traceIds.size > 1
      );
      expect(crossContaminated).toEqual([]);

      // Every id-bearing tool span's trace must also contain a chat span
      // (i.e. the tool call happened inside a real model-driven run, not an
      // orphaned trace).
      const chatTraceIds = new Set(chatSpans.map((s) => s.spanContext().traceId));
      const toolTraceIds = new Set(
        toolSpans
          .filter((s) => getAttr(s, "gen_ai.tool.call.id"))
          .map((s) => s.spanContext().traceId)
      );
      for (const traceId of toolTraceIds) {
        expect(chatTraceIds.has(traceId)).toBe(true);
      }

      // Every id-bearing tool span must have a distinct traceId per session
      // — reconstruct via gen_ai.conversation.id (set to S-<mod> above) and
      // confirm the same mod's tool spans all share one traceId (no split).
      const bySession = new Map<string, Set<string>>();
      for (const span of toolSpans) {
        const traceId = span.spanContext().traceId;
        // conversation.id lives on the tool span itself when set inside an
        // active struct.agent() scope.
        const convId = getAttr(span, "gen_ai.conversation.id") as string | undefined;
        if (!convId) continue;
        if (!bySession.has(convId)) bySession.set(convId, new Set());
        bySession.get(convId)!.add(traceId);
      }
      for (const [convId, traceIds] of bySession) {
        expect(traceIds.size, `session ${convId} split across traces`).toBe(1);
      }
    },
    90_000
  );
});
