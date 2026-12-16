/**
 * LIVE — real `ChatAnthropic.invoke(...)` under `setupBoth()` (both the
 * direct Anthropic patch AND the LangChain patch installed).
 *
 * The invariant under test: whichever integration owns the call, exactly ONE
 * chat span is exported — never zero (a leak) and never two (a suppression
 * failure). Whether pnpm hoisting aligns the `@anthropic-ai/sdk` instance
 * @langchain/anthropic bundles with the one this package patches is an
 * implementation detail we deliberately do not assert on: if aligned, the
 * provider-direct patch is suppressed by the LangChain BaseChatModel shadow
 * and the LangChain callback emits the one span; if misaligned, only the
 * (unsuppressed) provider patch fires. Either way: exactly one.
 */
import { HumanMessage } from "@langchain/core/messages";
import { afterEach, describe, expect, it } from "vitest";

import { unpatch as unpatchAnthropic } from "../../src/integrations/anthropic.js";
import { unpatch as unpatchLangchain } from "../../src/integrations/langchain.js";
import { resetPatchedIntegrations } from "../../src/integrations/index.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { HAVE_ANTHROPIC, LIVE_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

describe.skipIf(!HAVE_ANTHROPIC())("LIVE — LangChain + Anthropic suppression handshake", () => {
  // There is no global setup.ts for the live suite (vitest.live.config.ts
  // sets no `setupFiles`) — what actually isolates state between *files* is
  // vitest's per-file fork isolation (`pool: "forks"`). Within a single file
  // (multiple `it`s sharing one process/module registry), the monkey-patch
  // state in src/integrations/{anthropic,langchain}.ts IS shared, so we
  // unpatch explicitly here for consistency with anthropic-streaming.live.test.ts
  // and to avoid leaking a patched prototype into a later test added to this
  // file.
  afterEach(async () => {
    await unpatchAnthropic();
    await unpatchLangchain();
    resetPatchedIntegrations();
  });

  it(
    "real ChatAnthropic.invoke emits exactly one chat span with real usage tokens",
    async () => {
      const { spanExporter } = await setupBoth();
      const { ChatAnthropic } = await import("@langchain/anthropic");

      const model = new ChatAnthropic({
        model: LIVE_MODEL,
        maxTokens: 64,
        temperature: 0,
      });

      const result = await model.invoke([new HumanMessage("say hi")]);
      expect(result.content).toBeDefined();

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBe(1);
      const inputTokens = getAttr(chatSpans[0], "gen_ai.usage.input_tokens");
      expect(typeof inputTokens).toBe("number");
      expect(inputTokens as number).toBeGreaterThan(0);
      expect(getAttr(chatSpans[0], "gen_ai.provider.name")).toBe("anthropic");
    },
    30_000
  );
});
