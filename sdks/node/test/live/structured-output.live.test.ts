/**
 * LIVE — TS analogue of struct-sdk-python's demo_c_structured_output.py.
 *
 * Real `ChatAnthropic.withStructuredOutput(zodSchema)` forces a tool_choice
 * under the hood. Two invariants:
 *   1. No phantom `invoke_agent RunnableParallel*` / parser spans — the
 *      internal LangChain runnables that implement structured-output
 *      extraction must not be misclassified as user agents.
 *   2. The chat span carries `gen_ai.output.type === "json"`, and the forced
 *      tool's call id is NOT left in the pending-tool-call queue (it's
 *      consumed as a parse target, never dispatched to a real tool).
 *
 * FIXED SDK BUG (originally found by this live suite): `ChatAnthropic
 * .withStructuredOutput(schema)` (without `include_raw`) internally chains
 * through `@langchain/anthropic`'s `AnthropicToolsOutputParser`
 * (`@langchain/anthropic/dist/output_parsers.js`), which fires a LangChain
 * `on_chain_start` with `run_name = "AnthropicToolsOutputParser"`. That name
 * is now in the `INTERNAL_RUN_NAMES` denylist in
 * `src/integrations/langchain-callback.ts` (which already denied
 * `PydanticToolsParser`, `JsonOutputParser`, etc., and strips `RunnableParallel<raw>`
 * / `RunnableAssign<parsed,parsing_error>` — the `include_raw=true` shape).
 * The mocked e2e coverage in `test/e2e/langchain-anthropic.test.ts` only
 * exercises the `include_raw` shape, so this gap was never exercised until a
 * real `@langchain/anthropic` `withStructuredOutput()` call ran end-to-end
 * here — that's why this live sub-test exists as a permanent regression
 * guard for this TS-ecosystem-only denylist entry.
 */
import { afterEach, describe, expect, it } from "vitest";
import { z } from "zod";

import { unpatch as unpatchLangchain } from "../../src/integrations/langchain.js";
import { resetPatchedIntegrations } from "../../src/integrations/index.js";
import { findSpan, findSpans, getAttr } from "../helpers/span-assertions.js";
import { setupLangChainOnly } from "../helpers/e2e-setup.js";
import { HAVE_ANTHROPIC, LIVE_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

describe.skipIf(!HAVE_ANTHROPIC())("LIVE — structured output (withStructuredOutput)", () => {
  // There is no global setup.ts for the live suite (vitest.live.config.ts
  // sets no `setupFiles`) — vitest's per-file fork isolation is what
  // protects state between *files*. This file runs two `it`s against the
  // same process, so unpatch explicitly between them for consistency with
  // anthropic-streaming.live.test.ts.
  afterEach(async () => {
    await unpatchLangchain();
    resetPatchedIntegrations();
  });

  it(
    "real withStructuredOutput invoke: output.type=json, no dangling pending tool call",
    async () => {
      const { spanExporter } = await setupLangChainOnly();
      const { ChatAnthropic } = await import("@langchain/anthropic");
      const { popPendingToolCallId } = await import("../../src/context.js");

      const schema = z.object({
        summary: z.string().describe("one-line summary"),
        score: z.number().describe("0-100"),
      });

      const llm = new ChatAnthropic({ model: LIVE_MODEL, maxTokens: 128, temperature: 0 });
      const structured = llm.withStructuredOutput(schema, { name: "AnalysisRequest" });

      const result = await structured.invoke(
        "Analyze: revenue grew 12% last month."
      );
      expect(result).toBeDefined();
      expect(typeof (result as { summary?: unknown }).summary).toBe("string");

      const allSpanNames = spanExporter.getFinishedSpans().map((s) => s.name);

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBeGreaterThanOrEqual(1);
      const jsonChat = chatSpans.find(
        (s) => getAttr(s, "gen_ai.output.type") === "json"
      );
      expect(jsonChat, `expected a chat span with output.type=json among: ${allSpanNames.join(", ")}`).toBeDefined();

      // The forced structured-output tool name is never left pending —
      // it's consumed as a parse target, not dispatched as a real tool call.
      expect(popPendingToolCallId("AnalysisRequest")).toBeUndefined();

      // Sanity: findSpan still resolves to the same span set (no accidental
      // double-counting helper behavior).
      expect(findSpan(spanExporter, "chat ")).toBeDefined();
    },
    30_000
  );

  it(
    "real withStructuredOutput invoke produces no phantom invoke_agent RunnableParallel*/Parser spans",
    async () => {
      const { spanExporter } = await setupLangChainOnly();
      const { ChatAnthropic } = await import("@langchain/anthropic");

      const schema = z.object({
        summary: z.string().describe("one-line summary"),
        score: z.number().describe("0-100"),
      });

      const llm = new ChatAnthropic({ model: LIVE_MODEL, maxTokens: 128, temperature: 0 });
      const structured = llm.withStructuredOutput(schema, { name: "AnalysisRequest" });
      await structured.invoke("Analyze: revenue grew 12% last month.");

      const allSpanNames = spanExporter.getFinishedSpans().map((s) => s.name);
      const phantomAgentSpans = allSpanNames.filter(
        (name) =>
          name.startsWith("invoke_agent") &&
          ["Runnable", "Parser", "Assign", "Parallel"].some((k) => name.includes(k))
      );
      expect(phantomAgentSpans).toEqual([]);
    },
    30_000
  );
});
