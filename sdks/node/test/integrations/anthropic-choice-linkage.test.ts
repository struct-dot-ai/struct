import { InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { InMemoryLogRecordExporter, SimpleLogRecordProcessor } from "@opentelemetry/sdk-logs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK, firstFailureLogged } from "../../src/core.js";
import {
  _PatchContextForTest,
  _setActivePatchCtxForTest,
  _wrapCreateForTest,
} from "../../src/integrations/anthropic.js";
import { MockAnthropicResponse } from "../helpers/mock-anthropic.js";
import { findLog, findSpan } from "../helpers/span-assertions.js";

describe("Anthropic non-stream choice event links to the chat span on the async path", () => {
  let sdk: StructSDK;
  let spanExporter: InMemorySpanExporter;
  let logExporter: InMemoryLogRecordExporter;

  beforeEach(() => {
    sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      serviceName: "link",
      endpoint: "http://localhost:4318",
      contentCapture: ContentCaptureMode.EventOnly,
    });
    spanExporter = new InMemorySpanExporter();
    sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
    logExporter = new InMemoryLogRecordExporter();
    sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
    const ctx: _PatchContextForTest = {
      tracer: sdk.getTracer("struct-sdk-anthropic"),
      sdk,
      logger: sdk.getLogger("struct-sdk-anthropic"),
    };
    _setActivePatchCtxForTest(ctx);
  });
  afterEach(() => {
    _setActivePatchCtxForTest(undefined);
    firstFailureLogged.clear();
  });

  it("choice record carries the chat span's spanId (async original)", async () => {
    const resp = new MockAnthropicResponse({
      content: [{ type: "text", text: "hello" }],
      stopReason: "end_turn",
    });
    // Async original — resolves on a later microtask, dropping OTel context.
    const wrapped = _wrapCreateForTest((() => Promise.resolve(resp)) as never);
    await (wrapped.call({}, {
      model: "claude-3-5-sonnet",
      messages: [{ role: "user", content: "hi" }],
    } as never) as Promise<unknown>);

    const chat = findSpan(spanExporter, "chat claude-3-5-sonnet")!;
    const choice = findLog(logExporter, "gen_ai.choice")!;
    expect(choice.spanContext?.spanId).toBe(chat.spanContext().spanId);
  });
});
