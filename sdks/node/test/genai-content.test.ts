import { SpanKind } from "@opentelemetry/api";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { describe, expect, it } from "vitest";

import { getAgentSpan } from "../src/context.js";
import { StructSDK } from "../src/core.js";
import {
  emitChoiceEvent,
  emitMessageEvent,
  propagateUserPromptToParent,
} from "../src/genai-content.js";

function setup() {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "gc", endpoint: "http://localhost:4318" });
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  return { sdk, logExporter };
}

describe("genai-content shared emitters", () => {
  it("emitMessageEvent writes body-flip payload + provider + index, links to explicit span", () => {
    const { sdk, logExporter } = setup();
    const tracer = sdk.getTracer("t");
    const span = tracer.startSpan("chat x", { kind: SpanKind.CLIENT });
    const logger = sdk.getLogger("t");

    emitMessageEvent({
      logger,
      role: "user",
      parts: [{ type: "text", content: "hi" }],
      eventName: "gen_ai.user.message",
      provider: "openai",
      messageIndex: 3,
      span,
    });
    span.end();

    const recs = logExporter.getFinishedLogRecords();
    expect(recs).toHaveLength(1);
    const r = recs[0];
    expect(r.body).toBe("gen_ai.user.message");
    expect(r.attributes["event.name"]).toBe("gen_ai.user.message");
    expect(r.attributes["gen_ai.provider.name"]).toBe("openai");
    expect(r.attributes["gen_ai.message.index"]).toBe(3);
    expect(r.attributes["gen_ai.system"]).toBeUndefined();
    expect(JSON.parse(r.attributes["body"] as string)).toEqual({
      role: "user",
      parts: [{ type: "text", content: "hi" }],
    });
    // Explicit-span linkage: the record carries the chat span's ids.
    expect(r.spanContext?.spanId).toBe(span.spanContext().spanId);
  });

  it("emitChoiceEvent writes index/finish_reason/message, omits message.index", () => {
    const { sdk, logExporter } = setup();
    const logger = sdk.getLogger("t");
    emitChoiceEvent({
      logger,
      parts: [{ type: "text", content: "yo" }],
      finishReason: "stop",
      provider: "openai",
    });
    const r = logExporter.getFinishedLogRecords()[0];
    expect(r.attributes["event.name"]).toBe("gen_ai.choice");
    expect(r.attributes["gen_ai.message.index"]).toBeUndefined();
    expect(JSON.parse(r.attributes["body"] as string)).toEqual({
      index: 0,
      finish_reason: "stop",
      message: { role: "assistant", parts: [{ type: "text", content: "yo" }] },
    });
  });

  it("propagateUserPromptToParent stamps write-once on the enclosing agent span", async () => {
    const { sdk } = setup();
    await sdk.agent({ name: "a", sessionId: "s1" }, async () => {
      propagateUserPromptToParent([{ type: "text", content: "first" }]);
      propagateUserPromptToParent([{ type: "text", content: "second" }]); // ignored (write-once)
      // Read via the SDK's own ALS-backed accessor (`getAgentSpan`), not the
      // OTel global trace/context API: struct-sdk-typescript deliberately
      // never registers a global OTel context manager (see src/core.ts and
      // test/e2e/grouping.test.ts), so `trace.getSpan(otelContext.active())`
      // is always undefined here — `getAgentSpan()` is what
      // `propagateUserPromptToParent` itself uses to find this span.
      const agentSpan = getAgentSpan()!;
      const attrs = (agentSpan as unknown as { attributes: Record<string, unknown> }).attributes;
      const parsed = JSON.parse(attrs["gen_ai.input.messages"] as string);
      expect(parsed).toEqual([{ role: "user", parts: [{ type: "text", content: "first" }] }]);
    });
  });
});
