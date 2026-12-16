/**
 * LIVE — TS analogue of struct-sdk-python's demo_h2_literal_keepalive.py (a
 * production SSE keepalive serving shape), but SELF-CONTAINED: no
 * customer-repo dependency, just a real `llm.stream(...)` cancelled
 * mid-flight from a FOREIGN async context (a `setTimeout` callback), which is
 * the same shape as a client disconnecting mid-SSE-stream in a real server.
 *
 * Python asserts two invariants under a real disconnect:
 *   1. detach/context errors == 0
 *   2. exactly ONE invoke_agent span exported (the disconnect must not
 *      orphan/duplicate it)
 *
 * TS's context-propagation mechanism is AsyncLocalStorage, not OTel context
 * detach tokens, so there's no literal "Failed to detach context" message to
 * catch — but the INVARIANT is the contract, not the mechanism:
 *   1. Zero error/warn-level OTel diagnostics mentioning context/detach.
 *   2. Exactly one `invoke_agent` span exported.
 *   3. The chat span is ended (any status).
 *
 * The diag collector is installed BEFORE struct.init() so it captures any
 * diagnostics the SDK's context plumbing might emit during init or the run.
 */
import {
  DiagLogLevel,
  diag,
  type DiagLogger,
} from "@opentelemetry/api";
import { afterEach, describe, expect, it } from "vitest";

import { findSpans } from "../helpers/span-assertions.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { HAVE_ANTHROPIC, LIVE_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

class CollectingDiagLogger implements DiagLogger {
  readonly errors: string[] = [];
  readonly warns: string[] = [];
  error(message: string, ...args: unknown[]): void {
    this.errors.push([message, ...args.map(String)].join(" "));
  }
  warn(message: string, ...args: unknown[]): void {
    this.warns.push([message, ...args.map(String)].join(" "));
  }
  info(): void {}
  debug(): void {}
  verbose(): void {}
}

describe.skipIf(!HAVE_ANTHROPIC())("LIVE — serving-model disconnect (foreign-context cancel)", () => {
  afterEach(() => {
    diag.disable();
  });

  it(
    "client disconnect mid-stream: exactly one invoke_agent exported, chat span ended, no context/detach diagnostics",
    async () => {
      const collector = new CollectingDiagLogger();
      diag.setLogger(collector, DiagLogLevel.WARN);

      const { sdk, spanExporter } = await setupBoth();
      const { ChatAnthropic } = await import("@langchain/anthropic");

      const llm = new ChatAnthropic({ model: LIVE_MODEL, maxTokens: 256, temperature: 0 });

      const controller = new AbortController();
      const disconnectAfterMs = 60;

      // Fire the "client disconnect" from a FOREIGN async context — a
      // setTimeout callback runs on its own turn of the event loop, outside
      // any ALS scope the agent() call established. This mirrors a real HTTP
      // server's request-abort handler firing asynchronously.
      const disconnectTimer = setTimeout(() => controller.abort(), disconnectAfterMs);
      disconnectTimer.unref?.();

      await sdk.agent({ name: "omni", sessionId: "live-disconnect-session" }, async () => {
        // The whole call is wrapped, not just the consumer loop: LangChain's
        // Runnable.stream() buffers/pre-fetches the FIRST chunk before
        // returning ("to allow for initial errors to surface immediately" —
        // AsyncGeneratorWithSetup in @langchain/core/runnables/base.js), so
        // an abort landing during that pre-fetch throws from `await
        // llm.stream(...)` itself, not from the `for await` below. A real
        // disconnect can land at either point — both must be handled the
        // same way for the disconnect invariant to hold.
        try {
          const stream = await llm.stream(
            "Count slowly from 1 to 100, explaining each number in a full sentence.",
            { signal: controller.signal }
          );
          let chunks = 0;
          for await (const _chunk of stream) {
            void _chunk;
            chunks += 1;
            if (chunks >= 2 && controller.signal.aborted) {
              break;
            }
          }
        } catch {
          // Abort during setup or iteration can throw — expected; we only
          // assert on the telemetry invariants below, not on how the
          // consumer's own exception surfaces.
        }
      });

      // Let any pending microtasks/finalizers settle before inspecting spans.
      await new Promise((r) => setTimeout(r, 250));

      const invokeAgentSpans = findSpans(spanExporter, "invoke_agent");
      expect(invokeAgentSpans.length).toBe(1);

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans.length).toBe(1);
      // "ended" == exported by the SimpleSpanProcessor at all; an un-ended
      // span never reaches the in-memory exporter in the first place, so
      // this assertion (plus the count above) is the leak detector.
      expect(chatSpans[0].endTime).toBeDefined();

      const suspectDiagnostics = [...collector.errors, ...collector.warns].filter(
        (msg) => /context|detach/i.test(msg)
      );
      expect(suspectDiagnostics).toEqual([]);
    },
    30_000
  );
});
