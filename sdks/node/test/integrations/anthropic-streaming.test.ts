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
import {
  clearMocks,
  mockAnthropicSse,
} from "../helpers/anthropic-fixtures.js";
import {
  findSpan,
  findSpans,
  getAttr,
  toolCallIds,
} from "../helpers/span-assertions.js";

async function setupAnthropic(): Promise<{
  sdk: StructSDK;
  client: Anthropic;
  spanExporter: InMemorySpanExporter;
}> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  await patch(sdk);
  patchedIntegrations.add("anthropic");
  const client = new Anthropic({ apiKey: "test-key" });
  return { sdk, client, spanExporter };
}

describe("Anthropic integration — streaming", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
  });

  it("emits a chat span that finalizes at message_stop", async () => {
    mockAnthropicSse("chat-streaming.sse");
    const { client, spanExporter } = await setupAnthropic();
    const stream = client.messages.stream({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 500,
      messages: [{ role: "user", content: "hi" }],
    });
    const chunks: string[] = [];
    for await (const event of stream) {
      if (
        event.type === "content_block_delta" &&
        event.delta.type === "text_delta"
      ) {
        chunks.push(event.delta.text);
      }
    }
    const final = await stream.finalMessage();
    expect(chunks.join("")).toBe("Hello there!");

    // Exact count, not just presence — `client.messages.stream(...)` must
    // produce exactly ONE chat span. Regression guard: the real SDK's
    // `stream()` internally delegates to `messages.create({stream:true})` on
    // the same patched prototype; without suppressing that nested call this
    // silently produced a second, duplicate chat span (same
    // gen_ai.response.id) that the previous singular `findSpan()` (first
    // match) assertion masked.
    const chatSpans = findSpans(spanExporter, "chat claude-3-5-sonnet-20241022");
    expect(chatSpans.length).toBe(1);
    const span = chatSpans[0];
    expect(span).toBeDefined();
    expect(getAttr(span!, "gen_ai.operation.name")).toBe("chat");
    expect(getAttr(span!, "gen_ai.request.model")).toBe(
      "claude-3-5-sonnet-20241022"
    );
    // Response attrs should be populated from the final message
    expect(getAttr(span!, "gen_ai.response.finish_reasons")).toEqual([
      "end_turn",
    ]);
    expect(getAttr(span!, "gen_ai.usage.output_tokens")).toBe(5);
    expect(span!.status.code).toBe(SpanStatusCode.OK);
    expect(final.stop_reason).toBe("end_turn");
  });

  it("streaming with tool_use: pending queue populated, FIFO autofill works", async () => {
    mockAnthropicSse("chat-streaming-tool-use.sse");
    const { sdk, client, spanExporter } = await setupAnthropic();

    await sdk.agent({ name: "t" }, async () => {
      const stream = client.messages.stream({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "search" }],
      });
      // Drain the stream + await final
      for await (const _event of stream) {
        void _event;
      }
      await stream.finalMessage();
      // Autofill-path: subsequent tool call should pick up the id
      await sdk.tool({ name: "search" }, async () => ["result"]);
    });

    expect(toolCallIds(spanExporter)).toEqual(["toolu_01STREAM_TOOL"]);

    const chatSpan = findSpan(spanExporter, "chat ")!;
    expect(getAttr(chatSpan, "gen_ai.response.finish_reasons")).toEqual([
      "tool_use",
    ]);
  });

  it("stream iterator preserves conversation.id across awaits", async () => {
    mockAnthropicSse("chat-streaming.sse");
    const { sdk, client, spanExporter } = await setupAnthropic();

    // Create the stream inside an agent scope, but iterate it AFTER the scope
    // resolves — the iterator should still carry the conversation.id.
    let stream: ReturnType<typeof client.messages.stream> | null = null;
    await sdk.agent({ name: "outer", sessionId: "sess-propagate" }, async () => {
      stream = client.messages.stream({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 500,
        messages: [{ role: "user", content: "hi" }],
      });
      // Do NOT iterate yet — return early
    });

    // Outside the agent scope — the stream was created inside.
    // The chat span was created inside the agent scope with conversation.id
    // set. Iterate now; finalMessage resolves after iteration.
    for await (const _event of stream!) {
      void _event;
    }
    await stream!.finalMessage();

    const chatSpan = findSpan(spanExporter, "chat ")!;
    expect(getAttr(chatSpan, "gen_ai.conversation.id")).toBe("sess-propagate");
  });
});
