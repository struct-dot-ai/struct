/**
 * LIVE — real `openai` SDK against the real Responses API. Skips cleanly
 * (exit 0) with no OPENAI_API_KEY. Asserts emitted spans/logs in-memory (no
 * ingester). Set STRUCT_LIVE_ENV_FILE=<path-to-env-with-OPENAI_API_KEY>.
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
import { HAVE_OPENAI, OPENAI_MODEL, loadLiveEnv } from "./load-env.js";

loadLiveEnv();

async function setup() {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "test-agent-live", endpoint: "http://localhost:4318" });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  await patch(sdk);
  patchedIntegrations.add("openai");
  const client = new OpenAI({ apiKey: process.env.OPENAI_API_KEY });
  return { sdk, client, spanExporter, logExporter };
}

describe.skipIf(!HAVE_OPENAI())("LIVE — OpenAI Responses non-streaming", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it(
    "responses.create ends one chat span OK with usage + a choice event",
    async () => {
      const { sdk, client, spanExporter, logExporter } = await setup();
      await sdk.agent({ name: "live_probe", sessionId: "live-conv" }, async () => {
        const resp = await client.responses.create({
          model: OPENAI_MODEL,
          input: "Say hi in one word.",
          max_output_tokens: 32,
        });
        expect(resp.id).toBeTruthy();
      });

      const chatSpans = findSpans(spanExporter, "chat ");
      expect(chatSpans).toHaveLength(1);
      expect(chatSpans[0].status.code).toBe(SpanStatusCode.OK);
      expect(getAttr(chatSpans[0], "gen_ai.usage.output_tokens")).toBeGreaterThan(0);
      expect(getAttr(chatSpans[0], "gen_ai.conversation.id")).toBe("live-conv");

      const choice = findLog(logExporter, "gen_ai.choice")!;
      expect(JSON.parse(getLogBody(choice)).message.parts.length).toBeGreaterThan(0);
    },
    30_000
  );
});
