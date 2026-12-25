import { ChatOpenAI } from "@langchain/openai";
import { describe, expect, it } from "vitest";

import { setupBoth } from "../helpers/e2e-setup.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";

const reply = { id: "chatcmpl_counts", created: 1, model: "gpt-x" };

/** A real ChatOpenAI whose requests are answered locally, streamed when it asks for a stream. */
function modelReporting(reasoning_tokens: number | undefined): ChatOpenAI {
  const usage = {
    prompt_tokens: 11,
    completion_tokens: 7,
    total_tokens: 18,
    ...(reasoning_tokens === undefined ? {} : { completion_tokens_details: { reasoning_tokens } }),
  };
  const fetch: typeof globalThis.fetch = async (_url, init) => {
    const { stream } = JSON.parse(String(init?.body)) as { stream?: boolean };
    if (!stream) {
      const message = { role: "assistant", content: "Hello there" };
      const choices = [{ index: 0, message, finish_reason: "stop" }];
      return Response.json({ ...reply, object: "chat.completion", choices, usage });
    }
    const chunks = [
      { choices: [{ index: 0, delta: { role: "assistant", content: "Hello there" }, finish_reason: null }] },
      { choices: [{ index: 0, delta: {}, finish_reason: "stop" }] },
      { choices: [], usage },
    ].map((chunk) => JSON.stringify({ ...reply, object: "chat.completion.chunk", ...chunk }));
    const body = [...chunks, "[DONE]"].map((data) => `data: ${data}\n\n`).join("");
    return new Response(body, { headers: { "content-type": "text/event-stream" } });
  };
  return new ChatOpenAI({ model: "gpt-x", apiKey: "test-key", maxRetries: 0, configuration: { fetch } });
}

const calls = {
  "invoke()": (model: ChatOpenAI) => model.invoke("hi"),
  "stream()": async (model: ChatOpenAI) => {
    for await (const _ of await model.stream("hi"));
  },
};

describe.each(Object.entries(calls))("LangChain reasoning tokens — ChatOpenAI.%s", (_form, call) => {
  it.each([
    ["records the count OpenAI reports", 3, 3],
    ["records none when OpenAI leaves the count out", undefined, undefined],
    ["records none when the count is 0", 0, undefined],
  ])("%s", async (_case, reported, recorded) => {
    const { spanExporter } = await setupBoth();
    await call(modelReporting(reported));
    const spans = findSpans(spanExporter, "chat ");
    expect(spans).toHaveLength(1);
    expect(getAttr(spans[0], "gen_ai.provider.name")).toBe("openai");
    expect(getAttr(spans[0], "gen_ai.usage.input_tokens")).toBe(11);
    expect(getAttr(spans[0], "gen_ai.usage.output_tokens")).toBe(7);
    expect(getAttr(spans[0], "gen_ai.usage.reasoning.output_tokens")).toBe(recorded);
  });
});
