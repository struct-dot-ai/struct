/**
 * LIVE FULL-PIPELINE E2E — real `openai` SDK → real OpenAI API → real Struct ingest.
 *
 * The other live suites assert emitted spans purely IN-MEMORY against a dead
 * endpoint (no ingester needed). This one keeps that same in-memory assertion
 * style for a deterministic gate, but ALSO points the SDK at a REAL Struct
 * ingest endpoint and calls `shutdown()` to flush — so the emitted `chat {model}`
 * span + `gen_ai.choice` event actually travel the whole pipeline and land in
 * Struct end-to-end. Arrival in Struct is confirmed out-of-band by locating the
 * emitted `service.name` / `gen_ai.conversation.id` (logged below), matching how
 * the other live harnesses leave ingest verification to the operator.
 *
 * Opt-in + gated: runs only when OPENAI_API_KEY **and** STRUCT_INGEST_URL **and**
 * STRUCT_INGEST_KEY are all present; skips cleanly otherwise (exit 0), exactly
 * like every other live suite. Load them from a real service's env, e.g.:
 *
 *   STRUCT_LIVE_ENV_FILE=/path/to/env-with-openai-and-ingest-creds \
 *     npm --prefix sdks/node run test:live
 *
 * (or scope to just this file by appending `-- test/live/openai-ingest-e2e.live.test.ts`).
 */
import OpenAI from "openai";
import { SpanStatusCode } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { afterEach, describe, expect, it } from "vitest";

import { StructSDK } from "../../src/core.js";
import { patch, unpatch } from "../../src/integrations/openai.js";
import { patchedIntegrations } from "../../src/integrations/index.js";
import { findLog, findSpans, getAttr, getLogBody } from "../helpers/span-assertions.js";
import {
  HAVE_OPENAI,
  HAVE_STRUCT_INGEST,
  OPENAI_MODEL,
  loadLiveEnv,
  structIngestKey,
  structIngestUrl,
} from "./load-env.js";

loadLiveEnv();

const ENABLED = HAVE_OPENAI() && HAVE_STRUCT_INGEST();

describe.skipIf(!ENABLED)("LIVE E2E — OpenAI Responses → real Struct ingest", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it(
    "ships a real chat span + gen_ai.choice event through the SDK to the ingest",
    async () => {
      const sessionId = `openai-live-e2e-${Date.now()}`;
      const serviceName = "struct-sdk-ts-live-e2e";

      const sdk = new StructSDK();
      // Point at the REAL ingest (not the dead localhost the other suites use)
      // so the OTLP exporters actually deliver to Struct.
      sdk.init({
        ingestKey: structIngestKey(),
        endpoint: structIngestUrl(),
        serviceName,
        environment: "live-e2e",
      });
      const spanExporter = new InMemorySpanExporter();
      sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
      const logExporter = new InMemoryLogRecordExporter();
      sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
      await patch(sdk);
      patchedIntegrations.add("openai");

      const client = new OpenAI({ apiKey: process.env.OPENAI_API_KEY });
      await sdk.agent({ name: "openai_live_e2e", sessionId }, async () => {
        const resp = await client.responses.create({
          model: OPENAI_MODEL,
          instructions: "Answer in one short word.",
          input: "Say hello.",
          max_output_tokens: 32,
        });
        expect(resp.id).toBeTruthy();
      });

      // In-memory assertion (same verification style as the other live suites) —
      // a deterministic gate on the exact span/event shape.
      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans).toHaveLength(1);
      expect(chatSpans[0].status.code).toBe(SpanStatusCode.OK);
      expect(getAttr(chatSpans[0], "gen_ai.operation.name")).toBe("chat");
      expect(getAttr(chatSpans[0], "gen_ai.provider.name")).toBe("openai");
      expect(getAttr(chatSpans[0], "gen_ai.usage.input_tokens")).toBeGreaterThan(0);
      expect(getAttr(chatSpans[0], "gen_ai.usage.output_tokens")).toBeGreaterThan(0);
      expect(getAttr(chatSpans[0], "gen_ai.conversation.id")).toBe(sessionId);

      const choice = findLog(logExporter, "gen_ai.choice")!;
      expect(choice).toBeDefined();
      expect(JSON.parse(getLogBody(choice)).message.parts.length).toBeGreaterThan(0);

      // Flush the batch processors to the real ingest so the telemetry lands.
      await sdk.shutdown();

      // Surface the coordinates so the shipped telemetry can be located in Struct.
      console.log(
        `[live-e2e] shipped to ${structIngestUrl()} — service.name="${serviceName}" ` +
          `gen_ai.conversation.id="${sessionId}" model="${OPENAI_MODEL}" ` +
          `response.id="${getAttr(chatSpans[0], "gen_ai.response.id")}"`
      );
    },
    30_000
  );
});
