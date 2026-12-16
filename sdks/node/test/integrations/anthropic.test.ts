import Anthropic from "@anthropic-ai/sdk";
import { SpanStatusCode } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import { patch, unpatch } from "../../src/integrations/anthropic.js";
import { patchedIntegrations } from "../../src/integrations/index.js";
import {
  clearMocks,
  mockAnthropicJson,
} from "../helpers/anthropic-fixtures.js";
import {
  findLog,
  findLogs,
  findSpan,
  findSpans,
  getAttr,
  getLogBody,
  toolCallIds,
} from "../helpers/span-assertions.js";

interface AnthropicHarness {
  sdk: StructSDK;
  client: Anthropic;
  spanExporter: InMemorySpanExporter;
  logExporter: InMemoryLogRecordExporter;
}

async function setupAnthropic(
  contentCapture?: ContentCaptureMode
): Promise<AnthropicHarness> {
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
  patchedIntegrations.add("anthropic");

  const client = new Anthropic({ apiKey: "test-key" });
  return { sdk, client, spanExporter, logExporter };
}

describe("Anthropic integration — non-streaming chat", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("emits a chat span with required attributes", async () => {
    mockAnthropicJson("chat-basic.json");
    const { client, spanExporter } = await setupAnthropic();
    const response = await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 500,
      temperature: 0.7,
      messages: [{ role: "user", content: "hi" }],
    });
    expect(response.id).toBe("msg_01ABCD1234basic");

    const span = findSpan(spanExporter, "chat claude-3-5-sonnet-20241022");
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.operation.name")).toBe("chat");
    expect(getAttr(span!, "gen_ai.provider.name")).toBe("anthropic");
    expect(getAttr(span!, "gen_ai.request.model")).toBe(
      "claude-3-5-sonnet-20241022"
    );
    expect(getAttr(span!, "gen_ai.request.max_tokens")).toBe(500);
    expect(getAttr(span!, "gen_ai.request.temperature")).toBe(0.7);
    expect(getAttr(span!, "struct.input.message_count")).toBe(1);
    expect(getAttr(span!, "gen_ai.usage.input_tokens")).toBe(12);
    expect(getAttr(span!, "gen_ai.usage.output_tokens")).toBe(9);
    expect(getAttr(span!, "gen_ai.response.model")).toBe(
      "claude-3-5-sonnet-20241022"
    );
    expect(getAttr(span!, "gen_ai.response.finish_reasons")).toEqual([
      "end_turn",
    ]);
    expect(getAttr(span!, "gen_ai.response.id")).toBe("msg_01ABCD1234basic");
    expect(span!.status.code).toBe(SpanStatusCode.OK);
  });

  it("corrects input_tokens to include cache read + creation tokens", async () => {
    mockAnthropicJson("chat-with-cache.json");
    const { client, spanExporter } = await setupAnthropic();
    await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 500,
      messages: [{ role: "user", content: "hi" }],
    });
    const span = findSpan(spanExporter, "chat ")!;
    // 100 + 200 + 50 = 350
    expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(350);
    expect(getAttr(span, "gen_ai.usage.cache_read.input_tokens")).toBe(200);
    expect(getAttr(span, "gen_ai.usage.cache_creation.input_tokens")).toBe(50);
  });

  it("sets conversation.id from ALS when inside struct.agent()", async () => {
    mockAnthropicJson("chat-basic.json");
    const { sdk, client, spanExporter } = await setupAnthropic();
    await sdk.agent({ name: "outer", sessionId: "sess-parent" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 100,
        messages: [{ role: "user", content: "hi" }],
      });
    });
    const chatSpan = findSpan(spanExporter, "chat ")!;
    expect(getAttr(chatSpan, "gen_ai.conversation.id")).toBe("sess-parent");
  });

  it("records error on API failure", async () => {
    mockAnthropicJson("chat-error-400.json", 400);
    const { client, spanExporter } = await setupAnthropic();
    await expect(
      client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 100,
        messages: [],
      })
    ).rejects.toThrow();
    const span = findSpan(spanExporter, "chat ")!;
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(span, "error.type")).toBeDefined();
  });
});

describe("Anthropic integration — tool use + FIFO autofill", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("single tool_use: pending queue populated; struct.tool picks it", async () => {
    mockAnthropicJson("chat-tool-use.json");
    const { sdk, client, spanExporter } = await setupAnthropic();
    await sdk.agent({ name: "t" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "weather?" }],
      });
      await sdk.tool({ name: "get_weather" }, async () => ({ temp: 72 }));
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_01SEARCHABC"]);
  });

  it("FIFO: same tool name twice, two struct.tool calls match in order", async () => {
    mockAnthropicJson("chat-multi-tool-use.json");
    const { sdk, client, spanExporter } = await setupAnthropic();
    await sdk.agent({ name: "t" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "search twice" }],
      });
      await sdk.tool({ name: "search" }, async () => "A");
      await sdk.tool({ name: "search" }, async () => "B");
      await sdk.tool({ name: "calculate" }, async () => "C");
    });
    const byName: Record<string, (string | undefined)[]> = {};
    for (const span of findSpans(spanExporter, "execute_tool")) {
      const name = getAttr(span, "gen_ai.tool.name") as string;
      (byName[name] ??= []).push(
        getAttr(span, "gen_ai.tool.call.id") as string | undefined
      );
    }
    expect(byName.search).toEqual(["toolu_01SEARCH_A", "toolu_01SEARCH_B"]);
    expect(byName.calculate).toEqual(["toolu_01CALC_C"]);
  });

  it("explicit toolCallId overrides autofill", async () => {
    mockAnthropicJson("chat-tool-use.json");
    const { sdk, client, spanExporter } = await setupAnthropic();
    await sdk.agent({ name: "t" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "weather?" }],
      });
      await sdk.tool(
        { name: "get_weather", toolCallId: "toolu_EXPLICIT" },
        async () => ({ temp: 72 })
      );
      // Second call should pick up the original (autofilled) id
      await sdk.tool({ name: "get_weather" }, async () => ({ temp: 73 }));
    });
    expect(toolCallIds(spanExporter)).toEqual([
      "toolu_EXPLICIT",
      "toolu_01SEARCHABC",
    ]);
  });

  it("pending tool calls do not leak between sibling agent runs", async () => {
    mockAnthropicJson("chat-tool-use.json");
    const { sdk, client, spanExporter } = await setupAnthropic();
    await sdk.agent({ name: "first" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "weather?" }],
      });
      // don't call struct.tool — id stays pending
    });
    await sdk.agent({ name: "second" }, async () => {
      await sdk.tool({ name: "get_weather" }, async () => ({ temp: 72 }));
    });
    expect(toolCallIds(spanExporter)).toEqual([undefined]);
  });
});

describe("Anthropic integration — log events", () => {
  let harness: AnthropicHarness;
  beforeEach(async () => {
    clearMocks();
  });
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("EventOnly emits gen_ai.*.message and gen_ai.choice log records", async () => {
    mockAnthropicJson("chat-basic.json");
    harness = await setupAnthropic(ContentCaptureMode.EventOnly);
    await harness.client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hello" }],
      system: "You are a helpful assistant.",
    });

    // System + user + choice
    const systemLog = findLog(harness.logExporter, "gen_ai.system.message");
    expect(systemLog).toBeDefined();
    const userLog = findLog(harness.logExporter, "gen_ai.user.message");
    expect(userLog).toBeDefined();
    const choice = findLog(harness.logExporter, "gen_ai.choice");
    expect(choice).toBeDefined();
    // Body column holds the event tag; the structured JSON payload lives
    // on `attributes.body` (OTel logs convention). Check both.
    expect(choice!.body).toBe("gen_ai.choice");
    const choiceBody = JSON.parse(getLogBody(choice!));
    expect(choiceBody.finish_reason).toBe("stop");

    // Provider attribute key (parity C1 follow-up): log events must use the
    // current gen_ai.provider.name key, not the deprecated gen_ai.system,
    // mirroring struct-sdk-python's _emit_message_events/_emit_choice_event
    // (which stamp only gen_ai.provider.name, no back-compat gen_ai.system).
    for (const log of [systemLog!, userLog!, choice!]) {
      expect(log.attributes["gen_ai.provider.name"]).toBe("anthropic");
      expect(log.attributes["gen_ai.system"]).toBeUndefined();
    }

    // No span content attributes in EventOnly mode
    const span = findSpan(harness.spanExporter, "chat ")!;
    expect(getAttr(span, "gen_ai.input.messages")).toBeUndefined();
    expect(getAttr(span, "gen_ai.output.messages")).toBeUndefined();
  });

  it("SpanOnly sets span content attrs, no log events", async () => {
    mockAnthropicJson("chat-basic.json");
    harness = await setupAnthropic(ContentCaptureMode.SpanOnly);
    await harness.client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hello" }],
    });
    const span = findSpan(harness.spanExporter, "chat ")!;
    expect(getAttr(span, "gen_ai.input.messages")).toBeDefined();
    expect(getAttr(span, "gen_ai.output.messages")).toBeDefined();
    expect(findLogs(harness.logExporter, "gen_ai.user.message")).toHaveLength(0);
    expect(findLogs(harness.logExporter, "gen_ai.choice")).toHaveLength(0);
  });

  it("SpanAndEvent emits both", async () => {
    mockAnthropicJson("chat-basic.json");
    harness = await setupAnthropic(ContentCaptureMode.SpanAndEvent);
    await harness.client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hello" }],
    });
    const span = findSpan(harness.spanExporter, "chat ")!;
    expect(getAttr(span, "gen_ai.input.messages")).toBeDefined();
    expect(getAttr(span, "gen_ai.output.messages")).toBeDefined();
    expect(findLog(harness.logExporter, "gen_ai.user.message")).toBeDefined();
    expect(findLog(harness.logExporter, "gen_ai.choice")).toBeDefined();
  });

  it("None suppresses both span content and log events", async () => {
    mockAnthropicJson("chat-basic.json");
    harness = await setupAnthropic(ContentCaptureMode.None);
    await harness.client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hello" }],
    });
    const span = findSpan(harness.spanExporter, "chat ")!;
    expect(getAttr(span, "gen_ai.input.messages")).toBeUndefined();
    expect(getAttr(span, "gen_ai.output.messages")).toBeUndefined();
    expect(harness.logExporter.getFinishedLogRecords()).toHaveLength(0);
  });
});

describe("Anthropic integration — parent user-prompt propagation", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("sets gen_ai.input.messages on the parent invoke_agent span", async () => {
    mockAnthropicJson("chat-basic.json");
    const { sdk, client, spanExporter } = await setupAnthropic(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "outer" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 100,
        messages: [{ role: "user", content: "what's the weather?" }],
      });
    });
    const agentSpan = findSpan(spanExporter, "invoke_agent outer")!;
    const inputs = getAttr(agentSpan, "gen_ai.input.messages") as string;
    expect(inputs).toBeDefined();
    const parsed = JSON.parse(inputs);
    expect(parsed[0].role).toBe("user");
    expect(parsed[0].parts[0].content).toBe("what's the weather?");
  });

  it("None mode does NOT propagate the user prompt to the parent agent span", async () => {
    mockAnthropicJson("chat-basic.json");
    const { sdk, client, spanExporter } = await setupAnthropic(ContentCaptureMode.None);
    await sdk.agent({ name: "outer_none" }, async () => {
      await client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 100,
        messages: [{ role: "user", content: "private prompt" }],
      });
    });
    const agentSpan = findSpan(spanExporter, "invoke_agent outer_none")!;
    expect(getAttr(agentSpan, "gen_ai.input.messages")).toBeUndefined();
  });
});

describe("Anthropic integration — chat suppression (framework owns the chat)", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("emits no chat span when isGenAiSuppressed() is true for the call", async () => {
    mockAnthropicJson("chat-basic.json");
    const { client, spanExporter } = await setupAnthropic();
    const { runWithContext } = await import("../../src/context.js");

    await runWithContext({ suppressGenAi: true }, () =>
      client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 8,
        messages: [{ role: "user", content: "hi" }],
      })
    );

    expect(findSpans(spanExporter, "chat ").length).toBe(0);
  });

  it("emits exactly one chat span when not suppressed (control)", async () => {
    mockAnthropicJson("chat-basic.json");
    const { client, spanExporter } = await setupAnthropic();

    await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 8,
      messages: [{ role: "user", content: "hi" }],
    });

    expect(findSpans(spanExporter, "chat ").length).toBe(1);
  });
});

describe("Anthropic integration — tool_result is_error preservation", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("preserves tool_result is_error in gen_ai.input.messages", async () => {
    mockAnthropicJson("chat-basic.json");
    const { client, spanExporter } = await setupAnthropic(
      ContentCaptureMode.SpanOnly
    );
    const params = {
      model: "claude-sonnet-5",
      max_tokens: 64,
      messages: [
        { role: "user", content: "look up X" },
        {
          role: "assistant",
          content: [
            { type: "tool_use", id: "toolu_1", name: "lookup", input: { q: "X" } },
          ],
        },
        {
          role: "user",
          content: [
            {
              type: "tool_result",
              tool_use_id: "toolu_1",
              content: "entity not found",
              is_error: true,
            },
          ],
        },
      ],
    };
    await client.messages.create(params);
    const span = findSpan(spanExporter, "chat")!;
    const inputMessages = JSON.parse(
      String(getAttr(span, "gen_ai.input.messages"))
    );
    const toolResponsePart = inputMessages[2].parts[0];
    expect(toolResponsePart.type).toBe("tool_call_response");
    expect(toolResponsePart.is_error).toBe(true);
    // Non-error part shape unchanged: no is_error key on ordinary parts.
    expect("is_error" in inputMessages[0].parts[0]).toBe(false);
  });
});
