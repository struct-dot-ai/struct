import { SpanStatusCode } from "@opentelemetry/api";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../src/content-capture.js";
import { recordSpanError } from "../src/genai-content.js";
import { wrapCreate as wrapAnthropicCreate, wrapStream as wrapAnthropicStream } from "../src/integrations/anthropic.js";
import { patch as patchOpenAI, unpatch as unpatchOpenAI, wrapCreate as wrapOpenAICreate } from "../src/integrations/openai.js";
import { setupBoth, teardown } from "./helpers/e2e-setup.js";
import { createTestHarness, findSpan, getAttr } from "./helpers/span-assertions.js";

// a failed span carries the error's text (status message, exception message and
// stack) only with span content on; otherwise only its type. The text can quote the prompt.
const SECRET = "SECRET PROMPT TEXT";
const TEXT_OFF = [ContentCaptureMode.None, ContentCaptureMode.EventOnly];
const TEXT_ON = [ContentCaptureMode.SpanOnly, ContentCaptureMode.SpanAndEvent];

function exceptionEvent(span: ReadableSpan) {
  const events = span.events.filter((e) => e.name === "exception");
  expect(events).toHaveLength(1);
  return events[0]!.attributes ?? {};
}

function expectTypeOnly(span: ReadableSpan, type: string) {
  expect(span.status.code).toBe(SpanStatusCode.ERROR);
  expect(getAttr(span, "error.type")).toBe(type);
  expect(span.status.message).toBe(type);
  expect(Object.keys(exceptionEvent(span))).toEqual(["exception.type"]);
  expect(JSON.stringify(span.events)).not.toContain(SECRET);
}

describe("error text on spans", () => {
  it.each(TEXT_OFF)("%s: a failed agent and tool keep only the error type", async (mode) => {
    const { sdk, spanExporter } = createTestHarness({ contentCapture: mode });
    await expect(
      sdk.agent({ name: "checkout" }, () =>
        sdk.tool({ name: "lookup" }, async () => {
          throw new RangeError(`no order for ${SECRET}`);
        })
      )
    ).rejects.toThrow(RangeError);
    expectTypeOnly(findSpan(spanExporter, "execute_tool lookup")!, "RangeError");
    expectTypeOnly(findSpan(spanExporter, "invoke_agent checkout")!, "RangeError");
  });

  it.each(TEXT_ON)("%s: a failed agent keeps the error text", async (mode) => {
    const { sdk, spanExporter } = createTestHarness({ contentCapture: mode });
    await expect(
      sdk.agent({ name: "checkout" }, async () => {
        throw new RangeError(SECRET);
      })
    ).rejects.toThrow(RangeError);
    const span = findSpan(spanExporter, "invoke_agent checkout")!;
    expect(span.status.message).toBe(SECRET);
    const event = exceptionEvent(span);
    expect(event["exception.message"]).toBe(SECRET);
    expect(String(event["exception.stacktrace"])).toContain("RangeError");
  });

  it("the provider integrations' helper follows the same gate", () => {
    const { sdk, spanExporter } = createTestHarness({ contentCapture: ContentCaptureMode.EventOnly });
    const off = sdk.getTracer().startSpan("chat off");
    recordSpanError(off, new TypeError(SECRET), false);
    off.end();
    const on = sdk.getTracer().startSpan("chat on");
    recordSpanError(on, new TypeError(SECRET), true);
    on.end();
    expectTypeOnly(findSpan(spanExporter, "chat off")!, "TypeError");
    expect(findSpan(spanExporter, "chat on")!.status.message).toBe(SECRET);
  });
});

// The provider wrappers pass their own capture-mode flag: drive them, not just the helper.
describe("provider wrappers", () => {
  afterEach(async () => {
    await unpatchOpenAI();
    await teardown();
  });

  function expectGated(span: ReadableSpan, mode: ContentCaptureMode) {
    const text = JSON.stringify({ status: span.status.message, events: span.events.map((e) => e.attributes) });
    const on = mode === ContentCaptureMode.SpanOnly || mode === ContentCaptureMode.SpanAndEvent;
    expect(text.includes(SECRET), `${span.name} in ${mode}`).toBe(on);
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
  }

  it.each([...TEXT_OFF, ContentCaptureMode.SpanOnly])("%s: Anthropic create, stream create and stream()", async (mode) => {
    const { spanExporter } = await setupBoth({ captureContent: mode });
    const apiErr = new Error(`prompt too long: ${SECRET}`);
    const create = wrapAnthropicCreate((() => Promise.reject(apiErr)) as never);
    await expect(create.call({}, { model: "claude-a", messages: [] } as never) as Promise<unknown>).rejects.toBe(apiErr);
    await expect(
      create.call({}, { model: "claude-b", stream: true, messages: [] } as never) as Promise<unknown>
    ).rejects.toBe(apiErr);
    const stream = wrapAnthropicStream((() => {
      throw apiErr;
    }) as never);
    expect(() => stream.call({}, { model: "claude-c", messages: [] } as never)).toThrow(apiErr);
    for (const name of ["chat claude-a", "chat claude-b", "chat claude-c"]) {
      expectGated(findSpan(spanExporter, name)!, mode);
    }
  });

  it.each([...TEXT_OFF, ContentCaptureMode.SpanOnly])("%s: OpenAI create", async (mode) => {
    const { sdk, spanExporter } = createTestHarness({ contentCapture: mode });
    await patchOpenAI(sdk);
    const apiErr = new Error(`bad input: ${SECRET}`);
    const create = wrapOpenAICreate((() => Promise.reject(apiErr)) as never);
    await expect(create.call({}, { model: "gpt-5.5", input: SECRET } as never) as Promise<unknown>).rejects.toBe(apiErr);
    expectGated(findSpan(spanExporter, "chat gpt-5.5")!, mode);
  });
});
