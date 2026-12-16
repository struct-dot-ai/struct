import Anthropic from "@anthropic-ai/sdk";
import { afterEach, describe, expect, it } from "vitest";
import {
  clearMocks,
  mockAnthropicJson,
  mockAnthropicSse,
} from "../helpers/anthropic-fixtures.js";

describe("fixture bank smoke test (no patching)", () => {
  afterEach(() => clearMocks());

  it("loads a JSON fixture and returns a valid Anthropic Message via nock", async () => {
    mockAnthropicJson("chat-basic.json");
    const client = new Anthropic({ apiKey: "test-key" });
    const response = await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hello" }],
    });
    expect(response.id).toBe("msg_01ABCD1234basic");
    expect(response.model).toBe("claude-3-5-sonnet-20241022");
    expect(response.content[0]).toMatchObject({ type: "text" });
    expect(response.usage.input_tokens).toBe(12);
    expect(response.usage.output_tokens).toBe(9);
    expect(response.stop_reason).toBe("end_turn");
  });

  it("loads a tool-use fixture and exposes tool_use blocks", async () => {
    mockAnthropicJson("chat-tool-use.json");
    const client = new Anthropic({ apiKey: "test-key" });
    const response = await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "weather in SF?" }],
    });
    const toolUses = response.content.filter((b) => b.type === "tool_use");
    expect(toolUses).toHaveLength(1);
    expect(toolUses[0]).toMatchObject({
      type: "tool_use",
      id: "toolu_01SEARCHABC",
      name: "get_weather",
    });
    expect(response.stop_reason).toBe("tool_use");
  });

  it("loads a cache-usage fixture with cache tokens present", async () => {
    mockAnthropicJson("chat-with-cache.json");
    const client = new Anthropic({ apiKey: "test-key" });
    const response = await client.messages.create({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "hi" }],
    });
    const usage = response.usage as {
      input_tokens: number;
      output_tokens: number;
      cache_read_input_tokens?: number;
      cache_creation_input_tokens?: number;
    };
    expect(usage.input_tokens).toBe(100);
    expect(usage.cache_read_input_tokens).toBe(200);
    expect(usage.cache_creation_input_tokens).toBe(50);
  });

  it("streams SSE events and reassembles a final message", async () => {
    mockAnthropicSse("chat-streaming.sse");
    const client = new Anthropic({ apiKey: "test-key" });
    const stream = client.messages.stream({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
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
    expect(final.stop_reason).toBe("end_turn");
    expect(final.usage.output_tokens).toBe(5);
  });

  it("streams SSE tool-use and reassembles tool input", async () => {
    mockAnthropicSse("chat-streaming-tool-use.sse");
    const client = new Anthropic({ apiKey: "test-key" });
    const stream = client.messages.stream({
      model: "claude-3-5-sonnet-20241022",
      max_tokens: 100,
      messages: [{ role: "user", content: "search" }],
    });
    const final = await stream.finalMessage();
    const toolUse = final.content.find((b) => b.type === "tool_use");
    expect(toolUse).toBeDefined();
    expect((toolUse as { name: string; input: unknown }).name).toBe("search");
    expect((toolUse as { input: unknown }).input).toEqual({ query: "weather SF" });
    expect(final.stop_reason).toBe("tool_use");
  });

  it("surfaces 400 errors as Anthropic SDK errors", async () => {
    mockAnthropicJson("chat-error-400.json", 400);
    const client = new Anthropic({ apiKey: "test-key" });
    await expect(
      client.messages.create({
        model: "claude-3-5-sonnet-20241022",
        max_tokens: 100,
        messages: [],
      })
    ).rejects.toThrow();
  });
});
