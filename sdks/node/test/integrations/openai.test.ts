import OpenAI, { InternalServerError } from "openai";
import { SpanKind, SpanStatusCode } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { afterEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import {
  _wrapCreateForTest,
  _setActivePatchCtxForTest,
  patch,
  unpatch,
} from "../../src/integrations/openai.js";
import { patchedIntegrations } from "../../src/integrations/index.js";
import { makeOpenAIClient, responsesApiBody } from "../helpers/mock-openai.js";
import {
  findLog,
  findLogs,
  findSpan,
  findSpans,
  getAttr,
  getLogBody,
} from "../helpers/span-assertions.js";

interface Harness {
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
  logExporter: InMemoryLogRecordExporter;
}

async function setupOpenAI(contentCapture?: ContentCaptureMode): Promise<Harness> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    contentCapture,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  await patch(sdk);
  patchedIntegrations.add("openai");
  return { sdk, spanExporter, logExporter };
}

/** Decode the attributes.body payloads for events named `eventName`, in order. */
function events(logExporter: InMemoryLogRecordExporter, eventName: string): any[] {
  return findLogs(logExporter, eventName).map((r) => JSON.parse(getLogBody(r)));
}

describe("OpenAI Responses — chat span shape", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  function assertChatShape(span: import("@opentelemetry/sdk-trace-base").ReadableSpan) {
    expect(span.name).toBe("chat gpt-5.5");
    expect(span.kind).toBe(SpanKind.CLIENT);
    expect(getAttr(span, "gen_ai.operation.name")).toBe("chat");
    expect(getAttr(span, "gen_ai.provider.name")).toBe("openai");
    expect(getAttr(span, "gen_ai.request.model")).toBe("gpt-5.5");
    // input_tokens is cache-INCLUSIVE — report 100 as-is, NEVER 140.
    expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(100);
    expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(10);
    expect(getAttr(span, "gen_ai.usage.cache_read.input_tokens")).toBe(40);
    expect(getAttr(span, "gen_ai.usage.cache_read_input_tokens")).toBeUndefined();
    expect(getAttr(span, "gen_ai.usage.cache_creation.input_tokens")).toBeUndefined();
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBeUndefined();
    expect(getAttr(span, "gen_ai.response.model")).toBe("gpt-5.5");
    expect(getAttr(span, "gen_ai.response.id")).toBe("resp_abc123");
    expect(getAttr(span, "gen_ai.response.finish_reasons")).toEqual(["completed"]);
    expect(span.status.code).toBe(SpanStatusCode.OK);
  }

  it("sync required attrs + conversation.id + request attrs + parent nesting", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    const client = makeOpenAIClient();
    let resp: any;
    await sdk.agent({ name: "conformance_probe", sessionId: "conv-openai-sync" }, async () => {
      resp = await client.responses.create({
        model: "gpt-5.5",
        input: "hello",
        max_output_tokens: 64,
        temperature: 0.5,
        top_p: 0.9,
      });
    });
    expect(resp.output[0].content[0].text).toBe("hi there"); // response untouched

    const span = findSpan(spanExporter, "chat gpt-5.5")!;
    assertChatShape(span);
    expect(getAttr(span, "gen_ai.conversation.id")).toBe("conv-openai-sync");
    expect(getAttr(span, "gen_ai.request.max_tokens")).toBe(64);
    expect(getAttr(span, "gen_ai.request.temperature")).toBe(0.5);
    expect(getAttr(span, "gen_ai.request.top_p")).toBe(0.9);
    expect(getAttr(span, "struct.input.message_count")).toBe(1);

    const agentSpan = findSpan(spanExporter, "invoke_agent conformance_probe")!;
    expect(span.parentSpanContext?.spanId ?? (span as any).parentSpanId).toBe(
      agentSpan.spanContext().spanId
    );
  });

  it("list input counts its items", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    const client = makeOpenAIClient();
    await sdk.agent({ name: "probe", sessionId: "c" }, async () => {
      await client.responses.create({
        model: "gpt-5.5",
        input: [
          { type: "message", role: "user", content: [{ type: "input_text", text: "hello" }] },
          { type: "message", role: "user", content: [{ type: "input_text", text: "again" }] },
        ],
      });
    });
    expect(getAttr(findSpan(spanExporter, "chat gpt-5.5")!, "struct.input.message_count")).toBe(2);
  });

  it("reasoning tokens surface when present (subset of output_tokens)", async () => {
    const { spanExporter } = await setupOpenAI();
    const body = responsesApiBody({
      usage: { output_tokens: 42, output_tokens_details: { reasoning_tokens: 30 } },
    });
    await makeOpenAIClient({ body }).responses.create({ model: "gpt-5.5", input: "hi" });
    const span = findSpan(spanExporter, "chat gpt-5.5")!;
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBe(30);
    expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(42);
  });

  it("cache-write tokens surface as cache_creation when present", async () => {
    const { spanExporter } = await setupOpenAI();
    const body = responsesApiBody({
      usage: { input_tokens_details: { cached_tokens: 40, cache_write_tokens: 75 } },
    });
    await makeOpenAIClient({ body }).responses.create({ model: "gpt-5.5", input: "hi" });
    expect(
      getAttr(findSpan(spanExporter, "chat gpt-5.5")!, "gen_ai.usage.cache_creation.input_tokens")
    ).toBe(75);
  });

  it("no conversation.id outside an agent scope (never fabricated)", async () => {
    const { spanExporter } = await setupOpenAI();
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" });
    expect(getAttr(findSpan(spanExporter, "chat gpt-5.5")!, "gen_ai.conversation.id")).toBeUndefined();
  });
});

describe("OpenAI Responses — error path", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("500 → span ERROR + error.type; customer exception re-raises; no usage attrs", async () => {
    const { spanExporter } = await setupOpenAI();
    const client = makeOpenAIClient({ status: 500 });
    await expect(
      client.responses.create({ model: "gpt-5.5", input: "hello" })
    ).rejects.toBeInstanceOf(InternalServerError);
    const spans = findSpans(spanExporter, "chat gpt-5.5");
    expect(spans).toHaveLength(1);
    expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(spans[0], "error.type")).toBe("InternalServerError");
    expect(getAttr(spans[0], "gen_ai.usage.input_tokens")).toBeUndefined();
  });
});

describe("OpenAI Responses — streaming + suppression pass-through", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("hostile PromiseLike that settles callbacks TWICE: exactly one choice event, one span, result unchanged", async () => {
    const { logExporter, spanExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    const body = responsesApiBody();
    // A custom thenable that invokes onFulfilled twice, then onRejected —
    // observer settlement must be exactly-once (duplicate finalize = duplicate
    // choice events + duplicate pending tool-call ids).
    const hostileThenable = {
      then(onF: (v: unknown) => void, onR: (e: unknown) => void) {
        onF(body);
        onF(body);
        onR(new Error("late spurious rejection"));
        return this;
      },
    };
    const wrapped = _wrapCreateForTest((() => hostileThenable) as never);
    const out = wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never);
    expect(out).toBe(hostileThenable); // identity preserved
    expect(findLogs(logExporter, "gen_ai.choice")).toHaveLength(1);
    expect(findSpans(spanExporter, "chat gpt-5.5")).toHaveLength(1);
    expect(findSpans(spanExporter, "chat gpt-5.5")[0].status.code).toBe(SpanStatusCode.OK);
  });

  it("stream:true passes through uninstrumented (wrapper-level, deterministic)", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    const sentinel = {};
    const seen: Record<string, unknown> = {};
    const wrapped = _wrapCreateForTest(function (this: unknown, params: any) {
      Object.assign(seen, params);
      return sentinel;
    } as never);
    // Drive the wrapper with active ctx from setupOpenAI's patch() call.
    const result = wrapped.call({}, { model: "gpt-5.5", input: "hello", stream: true } as never);
    expect(result).toBe(sentinel);
    expect(seen.stream).toBe(true);
    expect(findSpans(spanExporter, "chat ")).toHaveLength(0);
  });

  it("suppressed call emits no duplicate span", async () => {
    const { spanExporter } = await setupOpenAI();
    const { runWithContext } = await import("../../src/context.js");
    const client = makeOpenAIClient();
    const resp = await runWithContext({ suppressGenAi: true }, () =>
      client.responses.create({ model: "gpt-5.5", input: "hello" })
    );
    expect((resp as any).output[0].content[0].text).toBe("hi there");
    expect(findSpans(spanExporter, "chat ")).toHaveLength(0);
  });
});

describe("OpenAI Responses — patch lifecycle", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("double-patch is idempotent (no wrapping a wrapper)", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    await patch(sdk); // second patch — per-method guard prevents re-wrap
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" });
    expect(findSpans(spanExporter, "chat gpt-5.5")).toHaveLength(1);
  });

  it("unpatch restores the original create", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    await unpatch();
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" });
    expect(findSpans(spanExporter, "chat gpt-5.5")).toHaveLength(0);
    // Re-patch with the already-initialized harness SDK (not `new StructSDK()`,
    // which has no tracer/logger provider until `.init()` runs) so the shared
    // `afterEach` `unpatch()` stays symmetric.
    await patch(sdk);
  });
});

describe("OpenAI Responses — function_call → tool linkage", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("execute_tool auto-links to the function_call's call_id", async () => {
    const { sdk, spanExporter } = await setupOpenAI();
    const body = responsesApiBody({
      output: [
        {
          type: "function_call",
          id: "fc_item_1",
          call_id: "call_123",
          name: "get_weather",
          arguments: '{"city":"SF"}',
          status: "completed",
        },
      ],
    });
    const client = makeOpenAIClient({ body });
    await sdk.agent({ name: "tool_probe", sessionId: "conv-tool-link" }, async () => {
      await client.responses.create({ model: "gpt-5.5", input: "weather?" });
      await sdk.tool({ name: "get_weather" }, async () => "ok");
    });
    const toolSpan = findSpan(spanExporter, "execute_tool get_weather")!;
    expect(getAttr(toolSpan, "gen_ai.tool.call.id")).toBe("call_123");
  });
});

describe("OpenAI Responses — content log events (EventOnly)", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("user message event from input item, with provider + conversation.id + index", async () => {
    const { sdk, logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "content_probe", sessionId: "conv-content" }, async () => {
      await makeOpenAIClient().responses.create({
        model: "gpt-5.5",
        instructions: "you are helpful",
        input: [
          { type: "message", role: "user", content: [{ type: "input_text", text: "what is 2+2?" }] },
        ],
      });
    });
    const user = events(logExporter, "gen_ai.user.message")[0];
    expect(user).toEqual({ role: "user", parts: [{ type: "text", content: "what is 2+2?" }] });
    const rec = findLog(logExporter, "gen_ai.user.message")!;
    expect(rec.attributes["gen_ai.provider.name"]).toBe("openai");
    expect(rec.attributes["gen_ai.conversation.id"]).toBe("conv-content");
    expect(rec.attributes["gen_ai.message.index"]).toBeDefined();
  });

  it("instructions → system.message at index 0, user at index 1", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      instructions: "the system prompt",
      input: [{ type: "message", role: "user", content: [{ type: "input_text", text: "hi" }] }],
    });
    const sys = findLog(logExporter, "gen_ai.system.message")!;
    expect(JSON.parse(getLogBody(sys))).toEqual({
      role: "system",
      parts: [{ type: "text", content: "the system prompt" }],
    });
    expect(sys.attributes["gen_ai.message.index"]).toBe(0);
    expect(findLog(logExporter, "gen_ai.user.message")!.attributes["gen_ai.message.index"]).toBe(1);
  });

  it("function_call input item → assistant.message with tool_call", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      input: [
        { type: "message", role: "user", content: [{ type: "input_text", text: "weather?" }] },
        { type: "function_call", call_id: "call_abc", name: "get_weather", arguments: '{"city":"SF"}' },
      ],
    });
    const parts = events(logExporter, "gen_ai.assistant.message").at(-1).parts;
    expect(parts).toEqual([
      { type: "tool_call", name: "get_weather", id: "call_abc", arguments: { city: "SF" } },
    ]);
  });

  it("function_call_output input item → tool.message", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      input: [{ type: "function_call_output", call_id: "call_abc", output: "sunny, 72F" }],
    });
    const tool = events(logExporter, "gen_ai.tool.message")[0];
    expect(tool).toEqual({
      role: "tool",
      parts: [{ type: "tool_call_response", id: "call_abc", response: "sunny, 72F" }],
    });
  });

  it("choice event from response.output text (status completed → stop)", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" });
    const choice = events(logExporter, "gen_ai.choice")[0];
    expect(choice.index).toBe(0);
    expect(choice.finish_reason).toBe("stop");
    expect(choice.message).toEqual({ role: "assistant", parts: [{ type: "text", content: "hi there" }] });
    expect(findLog(logExporter, "gen_ai.choice")!.attributes["gen_ai.message.index"]).toBeUndefined();
  });

  it("background response (status in_progress) emits NO choice + NO finish_reasons, keeps usage", async () => {
    const { logExporter, spanExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    const body = responsesApiBody({ status: "in_progress", output: [] });
    await makeOpenAIClient({ body }).responses.create({ model: "gpt-5.5", input: "bg" });
    // No terminal choice before the result exists.
    expect(findLogs(logExporter, "gen_ai.choice")).toHaveLength(0);
    const span = findSpan(spanExporter, "chat gpt-5.5")!;
    expect(getAttr(span, "gen_ai.response.finish_reasons")).toBeUndefined();
    // Usage skeleton still recorded.
    expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(100);
  });

  it("choice event includes function_call tool_call part", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    const body = responsesApiBody({
      output: [
        { type: "message", id: "msg_1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "calling tool", annotations: [] }] },
        { type: "function_call", id: "fc_1", call_id: "call_xyz", name: "search", arguments: '{"q":"otel"}', status: "completed" },
      ],
    });
    await makeOpenAIClient({ body }).responses.create({ model: "gpt-5.5", input: "search otel" });
    const parts = events(logExporter, "gen_ai.choice")[0].message.parts;
    expect(parts).toContainEqual({ type: "text", content: "calling tool" });
    expect(parts).toContainEqual({ type: "tool_call", name: "search", id: "call_xyz", arguments: { q: "otel" } });
  });

  it("input_image data-URL → blob part (256-cap, no base64 leak)", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    const b64 = "A".repeat(400);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      input: [
        { type: "message", role: "user", content: [
          { type: "input_text", text: "what is this?" },
          { type: "input_image", image_url: `data:image/png;base64,${b64}` },
        ] },
      ],
    });
    const blob = events(logExporter, "gen_ai.user.message")[0].parts.find((p: any) => p.type === "blob");
    expect(blob.modality).toBe("image");
    expect(blob.mime_type).toBe("image/png");
    expect(blob.content).toBe("A".repeat(256) + "...");
    expect("base64" in blob).toBe(false);
  });

  it("reasoning input item emits no event and never leaks encrypted_content", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      input: [
        { type: "message", role: "user", content: [{ type: "input_text", text: "think" }] },
        { type: "reasoning", id: "rs_1", encrypted_content: "SECRET-ENCRYPTED-BLOB", summary: [] },
      ],
    });
    expect(findLogs(logExporter, "gen_ai.user.message")).toHaveLength(1);
    expect(findLogs(logExporter, "gen_ai.assistant.message")).toHaveLength(0);
    for (const r of logExporter.getFinishedLogRecords()) {
      const body = (r.attributes["body"] as string) ?? "";
      expect(body).not.toContain("SECRET-ENCRYPTED-BLOB");
      expect(body).not.toContain("encrypted_content");
    }
  });

  it("bare string input emits a user message", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "just a string" });
    expect(events(logExporter, "gen_ai.user.message")).toEqual([
      { role: "user", parts: [{ type: "text", content: "just a string" }] },
    ]);
  });

  it("last user message propagates to the parent agent span", async () => {
    const { sdk, spanExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "prop_probe", sessionId: "conv-prop" }, async () => {
      await makeOpenAIClient().responses.create({
        model: "gpt-5.5",
        input: [
          { type: "message", role: "user", content: [{ type: "input_text", text: "first" }] },
          { type: "message", role: "user", content: [{ type: "input_text", text: "the last user turn" }] },
        ],
      });
    });
    const agentSpan = findSpan(spanExporter, "invoke_agent prop_probe")!;
    expect(JSON.parse(getAttr(agentSpan, "gen_ai.input.messages") as string)).toEqual([
      { role: "user", parts: [{ type: "text", content: "the last user turn" }] },
    ]);
  });

  it("choice log record links to the chat span (async path)", async () => {
    const { spanExporter, logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" });
    const chat = findSpan(spanExporter, "chat gpt-5.5")!;
    expect(findLog(logExporter, "gen_ai.choice")!.spanContext?.spanId).toBe(chat.spanContext().spanId);
  });

  it("parity acceptance: system + user + choice all present with non-empty parts", async () => {
    const { sdk, logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "parity_probe", sessionId: "conv-parity" }, async () => {
      await makeOpenAIClient().responses.create({
        model: "gpt-5.5",
        instructions: "be terse",
        input: [{ type: "message", role: "user", content: [{ type: "input_text", text: "ping" }] }],
      });
    });
    const names = new Set(
      logExporter.getFinishedLogRecords().map((r) => r.attributes["event.name"])
    );
    for (const n of ["gen_ai.system.message", "gen_ai.user.message", "gen_ai.choice"]) {
      expect(names.has(n)).toBe(true);
    }
    for (const p of events(logExporter, "gen_ai.system.message")) expect(p.parts.length).toBeGreaterThan(0);
    for (const p of events(logExporter, "gen_ai.user.message")) expect(p.parts.length).toBeGreaterThan(0);
    for (const p of events(logExporter, "gen_ai.choice")) expect(p.message.parts.length).toBeGreaterThan(0);
  });
});

describe("OpenAI Responses — span-content modes", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("SpanOnly sets content attrs, emits no log events", async () => {
    const { spanExporter, logExporter } = await setupOpenAI(ContentCaptureMode.SpanOnly);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      instructions: "sys prompt",
      input: [{ type: "message", role: "user", content: [{ type: "input_text", text: "hello there" }] }],
      tools: [{ type: "function", name: "search", description: "d", parameters: {} }],
    });
    const span = findSpan(spanExporter, "chat gpt-5.5")!;
    expect(JSON.parse(getAttr(span, "gen_ai.input.messages") as string)).toEqual([
      { role: "user", parts: [{ type: "text", content: "hello there" }] },
    ]);
    expect(JSON.parse(getAttr(span, "gen_ai.system_instructions") as string)).toEqual([
      { type: "text", content: "sys prompt" },
    ]);
    expect(getAttr(span, "gen_ai.tool.definitions")).toContain("search");
    const out = JSON.parse(getAttr(span, "gen_ai.output.messages") as string);
    expect(out[0].parts).toContainEqual({ type: "text", content: "hi there" });
    expect(logExporter.getFinishedLogRecords()).toHaveLength(0);
  });

  it("None mode does NOT propagate the user prompt to the parent agent span", async () => {
    const { sdk, spanExporter } = await setupOpenAI(ContentCaptureMode.None);
    await sdk.agent({ name: "none_probe", sessionId: "conv-none" }, async () => {
      await makeOpenAIClient().responses.create({
        model: "gpt-5.5",
        input: [
          { type: "message", role: "user", content: [{ type: "input_text", text: "private prompt" }] },
        ],
      });
    });
    const agentSpan = findSpan(spanExporter, "invoke_agent none_probe")!;
    expect(getAttr(agentSpan, "gen_ai.input.messages")).toBeUndefined();
  });

  it("EventOnly DOES propagate the prompt preview to the parent agent span (deliberate, python parity)", async () => {
    const { sdk, spanExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "eo_probe", sessionId: "conv-eo" }, async () => {
      await makeOpenAIClient().responses.create({
        model: "gpt-5.5",
        input: [
          { type: "message", role: "user", content: [{ type: "input_text", text: "preview me" }] },
        ],
      });
    });
    const agentSpan = findSpan(spanExporter, "invoke_agent eo_probe")!;
    expect(getAttr(agentSpan, "gen_ai.input.messages")).toBeDefined();
  });

  it("None emits no content anywhere but keeps usage skeleton", async () => {
    const { spanExporter, logExporter } = await setupOpenAI(ContentCaptureMode.None);
    await makeOpenAIClient().responses.create({ model: "gpt-5.5", instructions: "sys", input: "hello" });
    const span = findSpan(spanExporter, "chat gpt-5.5")!;
    expect(getAttr(span, "gen_ai.input.messages")).toBeUndefined();
    expect(getAttr(span, "gen_ai.output.messages")).toBeUndefined();
    expect(logExporter.getFinishedLogRecords()).toHaveLength(0);
    expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(100);
  });
});

describe("OpenAI Responses — truncation", () => {
  afterEach(async () => {
    await unpatch();
    patchedIntegrations.delete("openai");
  });

  it("oversized content is capped with the marker", async () => {
    const { logExporter } = await setupOpenAI(ContentCaptureMode.EventOnly);
    const { MAX_FIELD_SIZE, TRUNCATION_MARKER } = await import("../../src/truncation.js");
    const big = "x".repeat(MAX_FIELD_SIZE + 5000);
    await makeOpenAIClient().responses.create({
      model: "gpt-5.5",
      input: [{ type: "message", role: "user", content: [{ type: "input_text", text: big }] }],
    });
    const content = events(logExporter, "gen_ai.user.message")[0].parts[0].content;
    expect(content.endsWith(TRUNCATION_MARKER)).toBe(true);
    expect(content.length).toBe(MAX_FIELD_SIZE + TRUNCATION_MARKER.length);
  });
});
