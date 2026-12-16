import { SpanKind } from "@opentelemetry/api";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { describe, expect, it } from "vitest";

import { StructSDK } from "../src/core.js";
import {
  emitOpenAIChoiceEvent,
  emitOpenAIInputMessageEvents,
} from "../src/events.js";
import { findLog, findLogs, getLogBody } from "./helpers/span-assertions.js";

function setup() {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "eo", endpoint: "http://localhost:4318" });
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  return { sdk, logExporter, logger: sdk.getLogger("t") };
}

describe("emitOpenAIInputMessageEvents", () => {
  it("emits instructions as system at index 0, then user at index 1", () => {
    const { logExporter, logger, sdk } = setup();
    const span = sdk.getTracer("t").startSpan("chat x", { kind: SpanKind.CLIENT });
    emitOpenAIInputMessageEvents(
      logger,
      [{ type: "message", role: "user", content: [{ type: "input_text", text: "hi" }] }],
      "you are helpful",
      span
    );
    span.end();
    const sys = findLog(logExporter, "gen_ai.system.message")!;
    const user = findLog(logExporter, "gen_ai.user.message")!;
    expect(sys.attributes["gen_ai.message.index"]).toBe(0);
    expect(sys.attributes["gen_ai.provider.name"]).toBe("openai");
    expect(JSON.parse(getLogBody(sys))).toEqual({
      role: "system",
      parts: [{ type: "text", content: "you are helpful" }],
    });
    expect(user.attributes["gen_ai.message.index"]).toBe(1);
    expect(JSON.parse(getLogBody(user))).toEqual({
      role: "user",
      parts: [{ type: "text", content: "hi" }],
    });
    // Reasoning items must produce no event.
    expect(findLogs(logExporter, "gen_ai.assistant.message")).toHaveLength(0);
  });

  it("skips reasoning items and never emits encrypted_content", () => {
    const { logExporter, logger } = setup();
    emitOpenAIInputMessageEvents(
      logger,
      [
        { type: "message", role: "user", content: [{ type: "input_text", text: "think" }] },
        { type: "reasoning", encrypted_content: "SECRET-BLOB", summary: [] },
      ],
      undefined
    );
    expect(findLogs(logExporter, "gen_ai.user.message")).toHaveLength(1);
    for (const r of logExporter.getFinishedLogRecords()) {
      const body = (r.attributes["body"] as string) ?? "";
      expect(body).not.toContain("SECRET-BLOB");
      expect(body).not.toContain("encrypted_content");
    }
  });
});

describe("emitOpenAIChoiceEvent", () => {
  it("emits gen_ai.choice with the pre-mapped finish reason and assistant parts", () => {
    const { logExporter, logger } = setup();
    emitOpenAIChoiceEvent(
      logger,
      [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "hi there" }] }],
      "completed"
    );
    const choice = findLog(logExporter, "gen_ai.choice")!;
    expect(JSON.parse(getLogBody(choice))).toEqual({
      index: 0,
      finish_reason: "stop",
      message: { role: "assistant", parts: [{ type: "text", content: "hi there" }] },
    });
  });
});
