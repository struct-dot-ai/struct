/**
 * LIVE — real @anthropic-ai/sdk streaming lifecycle against the real API.
 *
 * Three shapes, one invariant each: every chat span started must be ENDED
 * (never leaked), with the correct terminal status:
 *   (a) `client.messages.stream(...)` drained via `for await` -> OK, usage set.
 *   (b) `client.messages.create({..., stream: true})` drained -> OK, usage set.
 *   (c) `client.messages.stream(...)` aborted via AbortController after the
 *       first event -> span ended with ERROR status.
 *
 * We assert the exported-span COUNT (one chat span per sub-test) rather than
 * response content — a leaked span (missing) or an un-finalized one (never
 * exported by SimpleSpanProcessor) is the actual failure mode we're
 * defending against.
 *
 * FIXED SDK BUG (originally found by this live suite): calling `client
 * .messages.stream(...)` used to emit TWO chat spans with the identical
 * `gen_ai.response.id` instead of one. Root cause: `@anthropic-ai/sdk`'s real
 * `Messages.prototype.stream()` implementation internally calls
 * `this.create({ ...params, stream: true }, ...)` (see
 * `MessageStream.prototype._createMessage` in
 * `@anthropic-ai/sdk/lib/MessageStream.js`), synchronously, before its first
 * `await` yields. Because `src/integrations/anthropic.ts` patches BOTH
 * `stream` and `create` on the same prototype, that internal call used to
 * resolve to our *patched* `create`, which saw `params.stream === true` and
 * re-delegated to a brand-new `wrapStream(original)` — instrumenting the
 * same underlying raw stream a second time and producing a second span.
 * Fixed by scoping `runWithContext({ suppressGenAi: true }, ...)` around the
 * original `stream()` call inside `wrapStream` — `wrapCreate` checks
 * `isGenAiSuppressed()` before its `stream === true` re-delegation branch and
 * falls through to the true raw `create` when suppressed. Reproduced
 * identically (and now covered as a regression guard) against the existing
 * nock-mocked unit fixture (`chat-streaming.sse` via
 * `test/integrations/anthropic-streaming.test.ts`'s own setup) — that test
 * file's exact-count assertion (`findSpans(...).length === 1`) was added
 * alongside this fix; it used to only use the *singular* `findSpan()` helper
 * (first match), which silently masked the duplicate span.
 * `messages.create({stream:true})` called directly (sub-test (b) below) does
 * NOT hit this path and was never affected.
 */
import Anthropic from "@anthropic-ai/sdk";
import { SpanStatusCode } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it } from "vitest";

import { StructSDK } from "../../src/core.js";
import { patch, unpatch } from "../../src/integrations/anthropic.js";
import { patchedIntegrations } from "../../src/integrations/index.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";
import { HAVE_ANTHROPIC, LIVE_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

async function setupAnthropicLive(): Promise<{
  sdk: StructSDK;
  client: Anthropic;
  spanExporter: InMemorySpanExporter;
}> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent-live",
    endpoint: "http://localhost:4318",
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  await patch(sdk);
  patchedIntegrations.add("anthropic");
  const client = new Anthropic({ apiKey: process.env.ANTHROPIC_API_KEY });
  return { sdk, client, spanExporter };
}

describe.skipIf(!HAVE_ANTHROPIC())("LIVE — Anthropic streaming lifecycle", () => {
  afterEach(async () => {
    await unpatch();
  });

  it(
    "messages.stream(...) consumed via for-await ends the chat span OK with usage",
    async () => {
      const { client, spanExporter } = await setupAnthropicLive();

      const stream = client.messages.stream({
        model: LIVE_MODEL,
        max_tokens: 32,
        messages: [{ role: "user", content: "Say hi in one word." }],
      });
      for await (const _event of stream) {
        void _event;
      }
      const final = await stream.finalMessage();
      expect(final.stop_reason).toBeTruthy();

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBe(1);
      expect(chatSpans[0].status.code).toBe(SpanStatusCode.OK);
      expect(getAttr(chatSpans[0], "gen_ai.usage.output_tokens")).toBeGreaterThan(0);
    },
    30_000
  );

  it(
    "messages.create({stream:true}) consumed via for-await ends the chat span OK with usage",
    async () => {
      const { client, spanExporter } = await setupAnthropicLive();

      const stream = await client.messages.create({
        model: LIVE_MODEL,
        max_tokens: 32,
        messages: [{ role: "user", content: "Say hi in one word." }],
        stream: true,
      });
      let sawStop = false;
      for await (const event of stream) {
        if (event.type === "message_stop") sawStop = true;
      }
      expect(sawStop).toBe(true);

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBe(1);
      expect(chatSpans[0].status.code).toBe(SpanStatusCode.OK);
      expect(getAttr(chatSpans[0], "gen_ai.usage.output_tokens")).toBeGreaterThan(0);
    },
    30_000
  );

  it(
    "messages.stream(...) aborted via AbortController ends the chat span with ERROR status",
    async () => {
      const { client, spanExporter } = await setupAnthropicLive();
      const controller = new AbortController();

      const stream = client.messages.stream(
        {
          model: LIVE_MODEL,
          max_tokens: 256,
          messages: [
            { role: "user", content: "Count slowly from 1 to 100, one number per line." },
          ],
        },
        { signal: controller.signal }
      );

      let seenFirstEvent = false;
      try {
        for await (const _event of stream) {
          void _event;
          if (!seenFirstEvent) {
            seenFirstEvent = true;
            controller.abort();
          } else {
            // Keep draining until the abort propagates and throws/ends.
          }
        }
      } catch {
        // Aborting mid-stream throws — expected; the span-ending behavior
        // (not the exception shape) is what we're asserting on below.
      }
      expect(seenFirstEvent).toBe(true);

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBe(1);
      expect(chatSpans[0].status.code).toBe(SpanStatusCode.ERROR);
    },
    30_000
  );
});
