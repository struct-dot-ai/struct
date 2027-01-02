import Anthropic from "@anthropic-ai/sdk";
import { ChatAnthropic } from "@langchain/anthropic";
import { BaseCallbackHandler } from "@langchain/core/callbacks/base";
import * as manager from "@langchain/core/callbacks/manager";
import { awaitAllCallbacks } from "@langchain/core/callbacks/promises";
import { describe, expect, it } from "vitest";

import { unpatch } from "../../src/integrations/langchain.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { findSpans } from "../helpers/span-assertions.js";

const answer = {
  id: "msg_callbacks",
  type: "message",
  role: "assistant",
  content: [{ type: "text", text: "Hello there" }],
  stop_reason: "end_turn",
  stop_sequence: null,
  usage: { input_tokens: 11, output_tokens: 7 },
};

/** Answers every Anthropic request locally, streamed when it asks for a stream. */
const fetch = (async (_url: unknown, init?: RequestInit) => {
  const { model, stream } = JSON.parse(String(init?.body)) as { model: string; stream?: boolean };
  if (model === "claude-broken") return Response.json({ type: "error" }, { status: 400 });
  if (!stream) return Response.json({ ...answer, model });
  const events = [
    { type: "message_start", message: { ...answer, model, content: [], stop_reason: null } },
    { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
    { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hello there" } },
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 } },
    { type: "message_stop" },
  ];
  const body = events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
  return new Response(body.join(""), { headers: { "content-type": "text/event-stream" } });
}) as never;

const chat = (model: string): ChatAnthropic =>
  new ChatAnthropic({ model, apiKey: "test-key", maxRetries: 0, clientOptions: { fetch } });

const callDirectly = (): Promise<unknown> =>
  new Anthropic({ apiKey: "test-key", maxRetries: 0, fetch }).messages.create({
    model: "claude-checker",
    max_tokens: 64,
    messages: [{ role: "user", content: "check" }],
  });

/** An app's callback handler that does `work` the first time LangChain runs `hook`. */
function handlerDoing(work: () => Promise<unknown>, hook: string, awaitHandlers = true) {
  class AppHandler extends BaseCallbackHandler {
    name = "app";
    override awaitHandlers = awaitHandlers;
    lc_prefer_chat_model_stream_events = hook === "handleChatModelStreamEvent";
  }
  let done = false;
  const callback = async () => {
    if (done) return;
    done = true;
    await work();
  };
  return Object.assign(new AppHandler(), { [hook]: callback });
}

const calls = {
  "invoke()": (model: ChatAnthropic, callbacks: BaseCallbackHandler[]) =>
    model.invoke("hi", { callbacks }),
  "stream()": async (model: ChatAnthropic, callbacks: BaseCallbackHandler[]) => {
    for await (const _ of await model.stream("hi", { callbacks }));
  },
};

const places = [
  ["handleChatModelStart", "invoke()", "claude-x"],
  ["handleChatModelStart", "stream()", "claude-x"],
  ["handleLLMNewToken", "stream()", "claude-x"],
  ["handleChatModelStreamEvent", "invoke()", "claude-x"],
  ["handleLLMEnd", "invoke()", "claude-x"],
  ["handleLLMEnd", "stream()", "claude-x"],
  ["handleLLMError", "invoke()", "claude-broken"],
  ["handleLLMError", "stream()", "claude-broken"],
] as const;

describe.each([
  ["awaited", true],
  ["background", false],
])("LangChain model callbacks — %s", (_mode, awaitHandlers) => {
  it.each(places)("a call made in %s of %s gets its own span", async (hook, form, model) => {
    const { spanExporter } = await setupBoth();
    const call = calls[form](chat(model), [handlerDoing(callDirectly, hook, awaitHandlers)]);
    await (model === "claude-broken" ? expect(call).rejects.toThrow() : call);
    await awaitAllCallbacks();
    const names = findSpans(spanExporter, "chat ").map((span) => span.name);
    expect(names.sort()).toEqual([`chat ${model}`, "chat claude-checker"].sort());
  });
});

describe("LangChain model callbacks", () => {
  it.each(Object.entries(calls))("a LangChain %s made in one gets one span", async (_form, call) => {
    const { spanExporter } = await setupBoth();
    const handler = handlerDoing(() => Promise.resolve(call(chat("claude-checker"), [])), "handleLLMEnd");
    await chat("claude-x").invoke("hi", { callbacks: [handler] });
    const names = findSpans(spanExporter, "chat ").map((span) => span.name);
    expect(names.sort()).toEqual(["chat claude-checker", "chat claude-x"]);
  });

  it("run through LangChain's own methods again after unpatch()", async () => {
    const wrapped = () =>
      [manager.CallbackManager, manager.CallbackManagerForLLMRun]
        .map((cls) => cls.prototype as unknown as Record<string, unknown>)
        .flatMap((proto) => Object.getOwnPropertyNames(proto).map((name) => [name, proto[name]] as const))
        .filter(([, value]) => (value as Record<symbol, unknown>)?.[Symbol.for("struct.wrapped")])
        .map(([name]) => name);
    await setupBoth();
    expect(wrapped()).toEqual(expect.arrayContaining(["handleChatModelStart", "handleLLMEnd"]));
    await unpatch();
    expect(wrapped()).toEqual([]);
  });
});
