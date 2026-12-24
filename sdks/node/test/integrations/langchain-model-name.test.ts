import { BaseChatModel } from "@langchain/core/language_models/chat_models";
import { AIMessage, AIMessageChunk } from "@langchain/core/messages";
import { ChatGenerationChunk, type ChatResult } from "@langchain/core/outputs";
import { describe, expect, it } from "vitest";

import { setupLangChainOnly } from "../helpers/e2e-setup.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";

/**
 * Names its model the way LangChain's Bedrock and Gemini classes do: in the metadata LangChain
 * attaches to each run. `parameters` is what other classes name it in.
 */
class ChatModel extends BaseChatModel {
  constructor(private readonly parameters: { model?: string } = {}) {
    super({});
  }

  _llmType(): string {
    return "chat_model";
  }

  getLsParams(options: this["ParsedCallOptions"]) {
    return { ...super.getLsParams(options), ls_model_name: "model-in-metadata" };
  }

  invocationParams(): Record<string, unknown> {
    return { inferenceConfig: { maxTokens: 64 }, ...this.parameters };
  }

  async _generate(): Promise<ChatResult> {
    return { generations: [{ text: "hello", message: new AIMessage("hello") }] };
  }

  async *_streamResponseChunks(): AsyncGenerator<ChatGenerationChunk> {
    yield new ChatGenerationChunk({ text: "hello", message: new AIMessageChunk("hello") });
  }
}

const calls = {
  "invoke()": (model: ChatModel, runName?: string) => model.invoke("hi", { runName }),
  "stream()": async (model: ChatModel, runName?: string) => {
    for await (const _ of await model.stream("hi", { runName }));
  },
};

describe.each(Object.entries(calls))("LangChain model name — %s", (_form, call) => {
  it.each([
    ["uses the name in the run's metadata", {}, undefined, "model-in-metadata"],
    ["prefers it to the name the app gave the run", {}, "draft-answer", "model-in-metadata"],
    ["prefers the name in the call's parameters", { model: "model-in-parameters" }, undefined, "model-in-parameters"],
  ])("%s", async (_case, parameters, runName, expected) => {
    const { spanExporter } = await setupLangChainOnly();
    await call(new ChatModel(parameters), runName);
    const spans = findSpans(spanExporter, "chat ");
    expect(spans.map((span) => span.name)).toEqual([`chat ${expected}`]);
    expect(getAttr(spans[0], "gen_ai.request.model")).toBe(expected);
  });
});
