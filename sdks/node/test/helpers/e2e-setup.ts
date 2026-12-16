import { AIMessage, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { BaseChatModel } from "@langchain/core/language_models/chat_models";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";

import type { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import { patch as patchAnthropic } from "../../src/integrations/anthropic.js";
import { patch as patchLangchain } from "../../src/integrations/langchain.js";
import { patchedIntegrations } from "../../src/integrations/index.js";

/** Fake chat models — extend BaseChatModel so LangChain's callback manager
 *  fires chat events. `invocationParams()` is what real providers implement
 *  to surface model/temperature to callbacks; mirror that here. */
export class FakeChatAnthropic extends BaseChatModel {
  modelName = "claude-3-5-sonnet-20241022";
  temperature = 0.5;
  private readonly response: AIMessage;

  constructor(response: AIMessage) {
    super({});
    this.response = response;
    Object.defineProperty(this.constructor, "name", { value: "ChatAnthropic" });
  }

  _llmType(): string {
    return "anthropic";
  }

  invocationParams(): Record<string, unknown> {
    return { model: this.modelName, temperature: this.temperature };
  }

  async _generate(_messages: BaseMessage[]): Promise<ChatResult> {
    return {
      generations: [
        {
          text:
            typeof this.response.content === "string" ? this.response.content : "",
          message: this.response,
        },
      ],
    };
  }
}

export class FakeChatOpenAI extends BaseChatModel {
  modelName = "gpt-4o";
  temperature = 0.7;
  private readonly response: AIMessage;

  constructor(response: AIMessage) {
    super({});
    this.response = response;
    Object.defineProperty(this.constructor, "name", { value: "ChatOpenAI" });
  }

  _llmType(): string {
    return "openai";
  }

  invocationParams(): Record<string, unknown> {
    return { model: this.modelName, temperature: this.temperature };
  }

  async _generate(_messages: BaseMessage[]): Promise<ChatResult> {
    return {
      generations: [
        {
          text:
            typeof this.response.content === "string" ? this.response.content : "",
          message: this.response,
        },
      ],
    };
  }
}

export async function setupBoth(opts?: {
  captureContent?: ContentCaptureMode;
}): Promise<{
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
}> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    contentCapture: opts?.captureContent,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  await patchAnthropic(sdk);
  patchedIntegrations.add("anthropic");
  await patchLangchain(sdk);
  patchedIntegrations.add("langchain");
  return { sdk, spanExporter };
}

export async function setupLangChainOnly(opts?: {
  captureContent?: ContentCaptureMode;
}): Promise<{
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
}> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    contentCapture: opts?.captureContent,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  await patchLangchain(sdk);
  patchedIntegrations.add("langchain");
  return { sdk, spanExporter };
}

export async function teardown(): Promise<void> {
  // Placeholder for cleanup logic if needed in the future
}
