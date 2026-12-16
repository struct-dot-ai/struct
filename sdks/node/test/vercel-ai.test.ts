/**
 * Vercel AI SDK integration — conformance, ownership, content, lifecycle and
 * fault-isolation tests.
 *
 * Exercises the REAL `generateText` / `streamText` with the AI SDK's own
 * OpenTelemetry integration (`@ai-sdk/otel`) registered by Struct, over the AI
 * SDK's `MockLanguageModelV4` (the model boundary).
 */
import { context, SpanKind, SpanStatusCode, type Span, type Tracer } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { InMemoryLogRecordExporter, SimpleLogRecordProcessor } from "@opentelemetry/sdk-logs";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  type ReadableSpan,
  type SpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { embed, generateSpeech, generateText, stepCountIs, streamText, tool, transcribe } from "ai";
import { MockEmbeddingModelV4, MockLanguageModelV4, MockSpeechModelV4, MockTranscriptionModelV4 } from "ai/test";
import { afterEach, describe, expect, it } from "vitest";
import { z } from "zod";

import { ContentCaptureMode } from "../src/content-capture.js";
import { runInFreshContext } from "../src/context.js";
import { StructSDK } from "../src/core.js";
import { patchedIntegrations } from "../src/integrations/index.js";
import { patch, StructTracer, unpatch } from "../src/integrations/vercel-ai.js";
import { MAX_FIELD_SIZE, TRUNCATION_MARKER } from "../src/truncation.js";
import { findLogs, getLogBody } from "./helpers/span-assertions.js";

const ALL_MODES = [
  ContentCaptureMode.None,
  ContentCaptureMode.EventOnly,
  ContentCaptureMode.SpanOnly,
  ContentCaptureMode.SpanAndEvent,
];

async function setup(mode: ContentCaptureMode = ContentCaptureMode.None) {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "vercel-ai", endpoint: "http://localhost:4318", contentCapture: mode });
  await sdk.ready;
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  // init() registered Struct's integration for its own SDK; bind it to this one.
  await unpatch();
  await patch(sdk);
  return { sdk, spanExporter, logExporter };
}

afterEach(async () => {
  await unpatch();
  patchedIntegrations.clear();
});

type Usage = { input: number; cacheRead: number; output: number };

function generated(content: unknown[], finish: "tool-calls" | "stop", usage: Usage, id: string) {
  return {
    content,
    finishReason: { unified: finish, raw: finish === "stop" ? "stop" : "tool_calls" },
    usage: {
      inputTokens: { total: usage.input, noCache: usage.input - usage.cacheRead, cacheRead: usage.cacheRead, cacheWrite: 0 },
      outputTokens: { total: usage.output, text: usage.output, reasoning: 0 },
    },
    warnings: [],
    response: { id, modelId: "gpt-4.1-mini-2025-04-14", timestamp: new Date(0) },
  };
}

/** A model that calls `get_weather` first, then answers. */
function toolThenAnswer(fail = false) {
  let calls = 0;
  return new MockLanguageModelV4({
    provider: "openai.responses",
    modelId: "gpt-4.1-mini",
    doGenerate: async () => {
      calls += 1;
      if (fail) throw new TypeError("model unreachable");
      if (calls === 1) {
        return generated(
          [{ type: "tool-call", toolCallId: "call_1", toolName: "get_weather", input: JSON.stringify({ city: "Paris" }) }],
          "tool-calls",
          { input: 50, cacheRead: 20, output: 5 },
          "resp_1"
        );
      }
      return generated([{ type: "text", text: "Rainy in Paris." }], "stop", { input: 60, cacheRead: 0, output: 4 }, "resp_2");
    },
  });
}

const tools = {
  get_weather: tool({
    description: "Current weather for a city.",
    inputSchema: z.object({ city: z.string() }),
    execute: async ({ city }: { city: string }) => `14C and raining in ${city}`,
  }),
};

function run(model = toolThenAnswer(), extra: Record<string, unknown> = {}) {
  return generateText({
    model,
    system: "Be brief.",
    prompt: "Weather in Paris?",
    tools,
    stopWhen: stepCountIs(3),
    maxRetries: 0,
    experimental_telemetry: { functionId: "weather" },
    ...extra,
  });
}

function spans(exporter: InMemorySpanExporter, prefix: string): ReadableSpan[] {
  return exporter.getFinishedSpans().filter((s) => s.name.startsWith(prefix));
}

function one(exporter: InMemorySpanExporter, prefix: string): ReadableSpan {
  const found = spans(exporter, prefix);
  expect(found.map((s) => s.name), exporter.getFinishedSpans().map((s) => s.name).join(", ")).toHaveLength(1);
  return found[0]!;
}

function parentId(span: ReadableSpan): string | undefined {
  return (span as unknown as { parentSpanContext?: { spanId: string } }).parentSpanContext?.spanId;
}

function byStart(list: ReadableSpan[]): ReadableSpan[] {
  return [...list].sort((a, b) => a.startTime[0] - b.startTime[0] || a.startTime[1] - b.startTime[1]);
}

/** Every span Struct's provider starts, and how many times each one ended. */
function trackLifecycle(sdk: StructSDK) {
  const started = new Map<string, string>();
  const ended = new Map<string, number>();
  sdk.addSpanProcessor({
    onStart: (span: { name: string; spanContext(): { spanId: string } }) => {
      started.set(span.spanContext().spanId, span.name);
    },
    onEnd: (span: ReadableSpan) => {
      const id = span.spanContext().spanId;
      ended.set(id, (ended.get(id) ?? 0) + 1);
    },
    forceFlush: async () => {},
    shutdown: async () => {},
  } as unknown as SpanProcessor);
  return {
    started,
    open: () => [...started].filter(([id]) => !ended.has(id)).map(([, name]) => name),
    endedMoreThanOnce: () => [...ended].filter(([, n]) => n > 1).map(([id]) => started.get(id)),
  };
}

const USAGE = {
  inputTokens: { total: 3, noCache: 3, cacheRead: 0, cacheWrite: 0 },
  outputTokens: { total: 2, text: 2, reasoning: 0 },
};

/** A streaming model that sends "Rai", then either stalls or finishes with "ny". */
function streamingModel(stall = false) {
  return new MockLanguageModelV4({
    provider: "openai.responses",
    modelId: "gpt-4.1-mini",
    doStream: async () => ({
      stream: new ReadableStream({
        async start(c) {
          c.enqueue({ type: "stream-start", warnings: [] });
          c.enqueue({ type: "text-start", id: "t" });
          c.enqueue({ type: "text-delta", id: "t", delta: "Rai" });
          if (stall) return; // never finishes
          await new Promise((r) => setTimeout(r, 5));
          c.enqueue({ type: "text-delta", id: "t", delta: "ny" });
          c.enqueue({ type: "text-end", id: "t" });
          c.enqueue({ type: "finish", finishReason: { unified: "stop", raw: "stop" }, usage: USAGE });
          c.close();
        },
      }),
    }),
  });
}

function answering(text: string, provider = "anthropic.messages", modelId = "claude-haiku-4-5") {
  return new MockLanguageModelV4({
    provider,
    modelId,
    doGenerate: async () => generated([{ type: "text", text }], "stop", { input: 3, cacheRead: 0, output: 2 }, "resp_inner"),
  });
}

describe("semconv conformance", () => {
  it("a tool-calling generateText is an agent with its chats and tool, without step spans", async () => {
    const { spanExporter } = await setup();
    const result = await run();

    expect(result.text).toBe("Rainy in Paris.");
    expect(spans(spanExporter, "step")).toHaveLength(0);
    const agent = one(spanExporter, "invoke_agent");
    const chats = byStart(spans(spanExporter, "chat"));
    const toolSpan = one(spanExporter, "execute_tool");
    expect(agent.name).toBe("invoke_agent weather");
    expect(agent.attributes["gen_ai.agent.name"]).toBe("weather");
    expect(agent.instrumentationScope.name).toBe("struct-sdk-vercel-ai");
    expect(chats).toHaveLength(2);
    for (const chat of chats) {
      expect(chat.name).toBe("chat gpt-4.1-mini");
      expect(chat.kind).toBe(SpanKind.CLIENT);
      expect(parentId(chat)).toBe(agent.spanContext().spanId);
      expect(chat.attributes["gen_ai.operation.name"]).toBe("chat");
      expect(chat.attributes["gen_ai.provider.name"]).toBe("openai");
      expect(chat.attributes["gen_ai.request.model"]).toBe("gpt-4.1-mini");
    }
    expect(chats[0]!.attributes["gen_ai.usage.input_tokens"]).toBe(50);
    expect(chats[0]!.attributes["gen_ai.usage.cache_read.input_tokens"]).toBe(20);
    expect(chats[0]!.attributes["gen_ai.usage.output_tokens"]).toBe(5);
    expect(chats[0]!.attributes["gen_ai.response.id"]).toBe("resp_1");
    expect(parentId(toolSpan)).toBe(agent.spanContext().spanId);
    expect(toolSpan.attributes["gen_ai.tool.name"]).toBe("get_weather");
    expect(toolSpan.attributes["gen_ai.tool.call.id"]).toBe("call_1");
    expect(spanExporter.getFinishedSpans().every((s) => s.status.code === SpanStatusCode.OK)).toBe(true);
  });

  it("usage stays on the chat spans: an emitted AI SDK agent span carries none", async () => {
    const { sdk, spanExporter } = await setup(ContentCaptureMode.EventOnly);
    await run(); // emits invoke_agent weather
    await sdk.agent({ name: "support", sessionId: "sess-usage" }, () => run()); // folds the twin

    const all = spanExporter.getFinishedSpans();
    const agents = all.filter((s) => s.attributes["gen_ai.operation.name"] === "invoke_agent");
    expect(agents.map((s) => s.name).sort()).toEqual(["invoke_agent support", "invoke_agent weather"]);
    for (const agent of agents) {
      expect(Object.keys(agent.attributes).filter((k) => k.startsWith("gen_ai.usage.")), agent.name).toEqual([]);
    }
    // Struct's session totals sum usage over every span: that must equal the chats' own.
    const chats = all.filter((s) => s.attributes["gen_ai.operation.name"] === "chat");
    const sum = (key: string, list: ReadableSpan[]) => list.reduce((n, s) => n + Number(s.attributes[key] ?? 0), 0);
    for (const key of ["gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens", "gen_ai.usage.cache_read.input_tokens"]) {
      expect(sum(key, all), key).toBe(sum(key, chats));
    }
    expect(sum("gen_ai.usage.input_tokens", chats)).toBe(220);
  });

  it("inside struct.agent the AI SDK's agent span is a twin: children nest under the manual span", async () => {
    const { sdk, spanExporter } = await setup(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "support", sessionId: "sess-ai" }, () => run());

    const agents = spans(spanExporter, "invoke_agent");
    expect(agents.map((s) => s.name)).toEqual(["invoke_agent support"]);
    const support = agents[0]!;
    for (const span of [...spans(spanExporter, "chat"), ...spans(spanExporter, "execute_tool")]) {
      expect(parentId(span)).toBe(support.spanContext().spanId);
      expect(span.attributes["gen_ai.conversation.id"]).toBe("sess-ai");
    }
    expect(support.attributes["gen_ai.provider.name"]).toBe("openai");
    // The prompt preview follows captureContent, so EventOnly writes it.
    expect(JSON.parse(String(support.attributes["gen_ai.input.messages"]))).toEqual([
      { role: "user", parts: [{ type: "text", content: "Weather in Paris?" }] },
    ]);
  });

  it("with the host's context manager, a generateText inside a struct.tool nests under the tool", async () => {
    // A host running the OpenTelemetry SDK has a global context manager, so
    // the tool span is the active parent and the AI SDK agent is no twin.
    const manager = new AsyncLocalStorageContextManager().enable();
    context.setGlobalContextManager(manager);
    try {
      const { sdk, spanExporter } = await setup();
      await sdk.agent({ name: "support" }, () => sdk.tool({ name: "research" }, () => run()));

      const toolSpan = one(spanExporter, "execute_tool research");
      const inner = one(spanExporter, "invoke_agent weather");
      expect(parentId(inner)).toBe(toolSpan.spanContext().spanId);
    } finally {
      context.disable();
    }
  });

  it("with the host's context manager, the twin is still folded into struct.agent", async () => {
    const manager = new AsyncLocalStorageContextManager().enable();
    context.setGlobalContextManager(manager);
    try {
      const { sdk, spanExporter } = await setup();
      await sdk.agent({ name: "support" }, () => run());
      expect(spans(spanExporter, "invoke_agent").map((s) => s.name)).toEqual(["invoke_agent support"]);
    } finally {
      context.disable();
    }
  });

  it("a streamed call read to the end is the same tree", async () => {
    const { spanExporter } = await setup();
    const model = new MockLanguageModelV4({
      provider: "anthropic.messages",
      modelId: "claude-sonnet-5",
      doStream: async () => ({
        stream: new ReadableStream({
          start(controller) {
            controller.enqueue({ type: "stream-start", warnings: [] });
            controller.enqueue({ type: "text-start", id: "t" });
            controller.enqueue({ type: "text-delta", id: "t", delta: "Rainy." });
            controller.enqueue({ type: "text-end", id: "t" });
            controller.enqueue({
              type: "finish",
              finishReason: { unified: "stop", raw: "end_turn" },
              usage: {
                inputTokens: { total: 45, noCache: 10, cacheRead: 30, cacheWrite: 5 },
                outputTokens: { total: 7, text: 7, reasoning: 0 },
              },
            });
            controller.close();
          },
        }),
      }),
    });
    const result = streamText({ model, prompt: "hi", experimental_telemetry: { functionId: "writer" } });
    expect(await result.text).toBe("Rainy.");
    const chat = one(spanExporter, "chat");
    expect(chat.attributes["gen_ai.provider.name"]).toBe("anthropic");
    expect(chat.attributes["gen_ai.usage.input_tokens"]).toBe(45);
    expect(chat.attributes["gen_ai.usage.cache_read.input_tokens"]).toBe(30);
    expect(chat.attributes["gen_ai.usage.cache_creation.input_tokens"]).toBe(5);
    expect(parentId(chat)).toBe(one(spanExporter, "invoke_agent writer").spanContext().spanId);
  });
});

describe("content capture", () => {
  for (const mode of ALL_MODES) {
    it(`follows the capture mode: ${mode}`, async () => {
      const { spanExporter, logExporter } = await setup(mode);
      await run();

      const eventsOn = mode === ContentCaptureMode.EventOnly || mode === ContentCaptureMode.SpanAndEvent;
      const spanOn = mode === ContentCaptureMode.SpanOnly || mode === ContentCaptureMode.SpanAndEvent;
      const captured = mode !== ContentCaptureMode.None;
      const [first, second] = byStart(spans(spanExporter, "chat"));
      const toolSpan = one(spanExporter, "execute_tool");
      const agent = one(spanExporter, "invoke_agent");

      // Usage and structure are never content.
      expect(first!.attributes["gen_ai.usage.input_tokens"]).toBe(50);
      expect(toolSpan.attributes["gen_ai.tool.call.id"]).toBe("call_1");

      for (const key of ["gen_ai.input.messages", "gen_ai.system_instructions", "gen_ai.tool.definitions", "gen_ai.output.messages"]) {
        expect(key in first!.attributes, `${key} on chat`).toBe(spanOn);
      }
      if (spanOn) {
        const followUp = JSON.parse(String(second!.attributes["gen_ai.input.messages"])) as Array<{ role: string }>;
        expect(followUp.map((m) => m.role)).toEqual(["user", "assistant", "tool"]);
      }
      expect("gen_ai.tool.call.arguments" in toolSpan.attributes).toBe(captured);
      expect("gen_ai.tool.call.result" in toolSpan.attributes).toBe(captured);
      expect("gen_ai.input.messages" in agent.attributes).toBe(captured);
      expect("gen_ai.output.messages" in agent.attributes).toBe(spanOn);

      if (eventsOn) {
        expect(findLogs(logExporter, "gen_ai.system.message")).toHaveLength(2);
        const user = findLogs(logExporter, "gen_ai.user.message");
        expect(user).toHaveLength(2); // one per chat: the follow-up resends the prompt
        expect(JSON.parse(getLogBody(user[0]!))).toEqual({ role: "user", parts: [{ type: "text", content: "Weather in Paris?" }] });
        expect(findLogs(logExporter, "gen_ai.assistant.message")).toHaveLength(1);
        expect(findLogs(logExporter, "gen_ai.tool.message")).toHaveLength(1);
        const choices = findLogs(logExporter, "gen_ai.choice").map((c) => JSON.parse(getLogBody(c)) as { finish_reason: string });
        expect(choices.map((c) => c.finish_reason)).toEqual(["tool_calls", "stop"]);
      } else {
        expect(logExporter.getFinishedLogRecords()).toHaveLength(0);
      }
    });
  }
});

describe("content limits and non-chat operations", () => {
  for (const mode of ALL_MODES) {
    it(`speech text and transcripts follow the capture mode: ${mode}`, async () => {
      const { spanExporter, logExporter } = await setup(mode);
      const speech = new MockSpeechModelV4({
        provider: "openai.speech",
        modelId: "tts-1",
        doGenerate: async () => ({
          audio: new Uint8Array([1, 2]),
          warnings: [],
          response: { timestamp: new Date(0), modelId: "tts-1" },
        }),
      });
      const transcriber = new MockTranscriptionModelV4({
        provider: "openai.transcription",
        modelId: "whisper-1",
        doGenerate: async () => ({
          text: "heard words",
          segments: [],
          language: "en",
          durationInSeconds: 1,
          warnings: [],
          response: { timestamp: new Date(0), modelId: "whisper-1" },
        }),
      });
      await generateSpeech({ model: speech, text: "secret words", maxRetries: 0 });
      await transcribe({ model: transcriber, audio: new Uint8Array([1, 2, 3]), maxRetries: 0 });

      const spanOn = mode === ContentCaptureMode.SpanOnly || mode === ContentCaptureMode.SpanAndEvent;
      const finished = spanExporter.getFinishedSpans();
      expect(finished.length).toBeGreaterThanOrEqual(2);
      const values = finished.flatMap((s) => Object.values(s.attributes).map(String));
      expect(values.some((v) => v.includes("secret words")), "speech text on a span").toBe(spanOn);
      expect(values.some((v) => v.includes("heard words")), "transcript on a span").toBe(spanOn);
      // Audio metadata is not content.
      expect(finished.some((s) => s.attributes["ai.request.audio.size"] === 3)).toBe(true);
      expect(logExporter.getFinishedLogRecords()).toHaveLength(0);
    });
  }

  it("message, system and tool content is cut to Struct's field limits on every span", async () => {
    const { spanExporter } = await setup(ContentCaptureMode.SpanOnly);
    const big = (c: string) => c.repeat(20_000);
    const answer = new MockLanguageModelV4({
      provider: "openai.responses",
      modelId: "gpt-4.1-mini",
      doGenerate: async (options) => {
        const hasToolResult = options.prompt.some((m) => m.role === "tool");
        return hasToolResult
          ? generated([{ type: "text", text: "Done." }], "stop", { input: 1, cacheRead: 0, output: 1 }, "resp_2")
          : generated(
              [{ type: "tool-call", toolCallId: "call_1", toolName: "echo", input: JSON.stringify({ text: big("a") }) }],
              "tool-calls",
              { input: 1, cacheRead: 0, output: 1 },
              "resp_1"
            );
      },
    });
    await generateText({
      model: answer,
      system: big("s"),
      prompt: big("p"),
      tools: {
        echo: tool({
          description: "Echo.",
          inputSchema: z.object({ text: z.string() }),
          execute: async () => big("r"),
        }),
      },
      stopWhen: stepCountIs(3),
      maxRetries: 0,
      experimental_telemetry: { functionId: "echo" },
    });

    const capped = MAX_FIELD_SIZE + TRUNCATION_MARKER.length;
    const [first] = byStart(spans(spanExporter, "chat"));
    const input = JSON.parse(String(first!.attributes["gen_ai.input.messages"])) as Array<{ parts: Array<{ content: string }> }>;
    expect(input[0]!.parts[0]!.content).toHaveLength(capped);
    expect(input[0]!.parts[0]!.content.endsWith(TRUNCATION_MARKER)).toBe(true);
    const system = JSON.parse(String(first!.attributes["gen_ai.system_instructions"])) as Array<{ content: string }>;
    expect(system[0]!.content).toHaveLength(capped);
    const agentInput = JSON.parse(String(one(spanExporter, "invoke_agent").attributes["gen_ai.input.messages"])) as Array<{
      parts: Array<{ content: string }>;
    }>;
    expect(agentInput[0]!.parts[0]!.content).toHaveLength(capped);
    const toolSpan = one(spanExporter, "execute_tool");
    expect(String(toolSpan.attributes["gen_ai.tool.call.arguments"]).length).toBe(8192);
    expect(String(toolSpan.attributes["gen_ai.tool.call.result"]).length).toBe(8192);
  });

  it("an oversized tool definition keeps its name, type and schema", async () => {
    const { spanExporter } = await setup(ContentCaptureMode.SpanOnly);
    await run(toolThenAnswer(), {
      tools: {
        get_weather: tool({
          description: "d".repeat(150_000),
          inputSchema: z.object({ city: z.string() }),
          execute: async ({ city }: { city: string }) => `14C and raining in ${city}`,
        }),
      },
    });
    const [first] = byStart(spans(spanExporter, "chat"));
    const definitions = JSON.parse(String(first!.attributes["gen_ai.tool.definitions"])) as Array<Record<string, unknown>>;
    expect(definitions).toHaveLength(1);
    expect(definitions[0]!.type).toBe("function");
    expect(definitions[0]!.name).toBe("get_weather");
    expect(String(definitions[0]!.description)).toHaveLength(MAX_FIELD_SIZE + TRUNCATION_MARKER.length);
    expect((definitions[0]!.inputSchema as { properties?: unknown }).properties).toEqual({ city: { type: "string" } });
  });

  for (const mode of ALL_MODES) {
    it(`chat content is held for events only while they can be emitted: ${mode}`, async () => {
      const { sdk } = await setup(mode);
      const span = new StructTracer(sdk).startSpan("chat gpt-4.1-mini", {
        attributes: { "gen_ai.operation.name": "chat", "gen_ai.provider.name": "openai" },
      });
      span.setAttribute(
        "gen_ai.input.messages",
        JSON.stringify([{ role: "user", parts: [{ type: "text", content: "x".repeat(1_400_000) }] }])
      );
      const held = (span as unknown as { content: Map<string, string> }).content;
      const eventsOn = mode === ContentCaptureMode.EventOnly || mode === ContentCaptureMode.SpanAndEvent;
      expect(held.size).toBe(eventsOn ? 1 : 0);
      if (eventsOn) expect(held.get("gen_ai.input.messages")!.length).toBeLessThan(20_000);
      span.end();
      expect(held.size).toBe(0);
    });
  }
});

describe("errors and fault isolation", () => {
  it("a model error reaches the caller and marks the spans", async () => {
    const { spanExporter } = await setup();
    await expect(run(toolThenAnswer(true))).rejects.toThrow("model unreachable");

    const chat = one(spanExporter, "chat");
    expect(chat.status.code).toBe(SpanStatusCode.ERROR);
    expect(chat.attributes["error.type"]).toBe("TypeError");
    expect(one(spanExporter, "invoke_agent").status.code).toBe(SpanStatusCode.ERROR);
  });

  it.each([ContentCaptureMode.None, ContentCaptureMode.EventOnly, ContentCaptureMode.SpanOnly])(
    "%s: the error's text reaches the spans only with span content on",
    async (mode) => {
      const { spanExporter } = await setup(mode);
      await expect(run(toolThenAnswer(true))).rejects.toThrow("model unreachable");
      const textOn = mode === ContentCaptureMode.SpanOnly;
      for (const span of [one(spanExporter, "chat"), one(spanExporter, "invoke_agent")]) {
        const text = JSON.stringify({ status: span.status.message, events: span.events.map((e) => e.attributes) });
        expect(text.includes("model unreachable"), span.name).toBe(textOn);
      }
    }
  );

  it("error.type is the exception's class name, like the other integrations, not its name", async () => {
    // The AI SDK's own errors look like this: class APICallError, name "AI_APICallError".
    class ProviderDownError extends Error {
      override name = "AI_ProviderDownError";
    }
    const failure = new ProviderDownError("provider down");
    const { spanExporter } = await setup();
    const model = new MockLanguageModelV4({
      provider: "openai.responses",
      modelId: "gpt-4.1-mini",
      doGenerate: async () => {
        throw failure;
      },
    });
    await expect(run(model)).rejects.toBe(failure);

    for (const span of [one(spanExporter, "chat"), one(spanExporter, "invoke_agent")]) {
      expect(span.status.code, span.name).toBe(SpanStatusCode.ERROR);
      expect(span.attributes["error.type"], span.name).toBe("ProviderDownError");
    }
  });

  for (const method of ["setAttribute", "end", "recordException"] as const) {
    it(`a broken span (${method} throws) never breaks the call`, async () => {
      const { sdk } = await setup(ContentCaptureMode.SpanAndEvent);
      const real = sdk.getTracer.bind(sdk);
      (sdk as unknown as { getTracer: (name?: string) => Tracer }).getTracer = (name?: string) => {
        const tracer = real(name);
        return {
          startSpan: (...args: Parameters<Tracer["startSpan"]>) => {
            const span = tracer.startSpan(...args);
            (span as unknown as Record<string, unknown>)[method] = () => {
              throw new Error(`${method} boom`);
            };
            return span;
          },
          startActiveSpan: tracer.startActiveSpan.bind(tracer),
        } as Tracer;
      };
      await unpatch();
      await patch(sdk);
      const result = await run();
      expect(result.text).toBe("Rainy in Paris.");
    });
  }

  it("the facade contains span faults itself, whatever the AI SDK catches", async () => {
    const { sdk, spanExporter } = await setup(ContentCaptureMode.SpanAndEvent);
    const real = sdk.getTracer.bind(sdk);
    let broken = false;
    (sdk as unknown as { getTracer: (name?: string) => Tracer }).getTracer = (name?: string) => {
      const tracer = real(name);
      return {
        startSpan: (...args: Parameters<Tracer["startSpan"]>) => {
          const span = tracer.startSpan(...args) as unknown as Record<string, (...a: unknown[]) => unknown>;
          for (const method of ["setAttribute", "addEvent", "setStatus", "recordException", "updateName", "isRecording", "end"]) {
            const original = span[method]!.bind(span);
            span[method] = (...a: unknown[]) => {
              if (broken) throw new Error(`${method} boom`);
              return original(...a);
            };
          }
          return span as unknown as Span;
        },
        startActiveSpan: tracer.startActiveSpan.bind(tracer),
      } as Tracer;
    };
    const tracer = new StructTracer(sdk);
    const span = tracer.startSpan("chat gpt-4.1-mini", {
      attributes: { "gen_ai.operation.name": "chat", "gen_ai.provider.name": "openai" },
    });
    expect(span.isRecording()).toBe(true);
    broken = true;
    const hostile = Object.defineProperty({}, "gen_ai.response.id", {
      enumerable: true,
      get() {
        throw new Error("getter boom");
      },
    }) as Record<string, string>;
    expect(() => {
      span.setAttribute("gen_ai.output.messages", "[]");
      span.setAttributes(hostile);
      span.addEvent("delta");
      span.recordException(new TypeError("bad"));
      span.setStatus({ code: SpanStatusCode.ERROR });
      span.updateName("chat other");
      span.isRecording();
      span.end();
    }).not.toThrow();
    expect(spanExporter.getFinishedSpans()).toHaveLength(0);
  });

  it("a span ended twice is exported once with its events once", async () => {
    const { sdk, spanExporter, logExporter } = await setup(ContentCaptureMode.EventOnly);
    // Count the underlying span's own end() calls: OTel ignores a second end and the
    // event buffer is already cleared, so only this sees a missing exactly-once guard.
    const real = sdk.getTracer.bind(sdk);
    let underlyingEnds = 0;
    (sdk as unknown as { getTracer: (name?: string) => Tracer }).getTracer = (name?: string) => {
      const inner = real(name);
      return {
        startSpan: (...args: Parameters<Tracer["startSpan"]>) => {
          const span = inner.startSpan(...args);
          const end = span.end.bind(span);
          span.end = (...endArgs: Parameters<Span["end"]>) => {
            underlyingEnds += 1;
            end(...endArgs);
          };
          return span;
        },
        startActiveSpan: inner.startActiveSpan.bind(inner),
      } as Tracer;
    };
    const tracer = new StructTracer(sdk);
    const span = tracer.startSpan("chat gpt-4.1-mini", {
      attributes: {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "openai",
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: "hi" }] }]),
      },
    });
    span.setAttribute(
      "gen_ai.output.messages",
      JSON.stringify([{ role: "assistant", parts: [{ type: "text", content: "hello" }], finish_reason: "stop" }])
    );
    span.end();
    span.end();
    expect(underlyingEnds).toBe(1);
    expect(spanExporter.getFinishedSpans()).toHaveLength(1);
    expect(findLogs(logExporter, "gen_ai.user.message")).toHaveLength(1);
    expect(findLogs(logExporter, "gen_ai.choice")).toHaveLength(1);
  });

  it("telemetry turned off for a call, or replaced by the call's own integrations, emits nothing", async () => {
    const { spanExporter } = await setup();
    await run(toolThenAnswer(), { experimental_telemetry: { isEnabled: false } });
    await run(toolThenAnswer(), { experimental_telemetry: { integrations: [] } });
    expect(spanExporter.getFinishedSpans()).toHaveLength(0);
  });
});

describe("activation and lifecycle", () => {
  it("registers once and unpatch removes exactly Struct's integration", async () => {
    const { sdk } = await setup();
    const registry = (globalThis as unknown as { AI_SDK_TELEMETRY_INTEGRATIONS: unknown[] }).AI_SDK_TELEMETRY_INTEGRATIONS;
    const before = registry.length;
    await patch(sdk);
    expect(registry.length).toBe(before);
    await unpatch();
    expect(registry.length).toBe(before - 1);
  });

  it("init() auto-instruments the AI SDK", async () => {
    await unpatch();
    patchedIntegrations.clear();
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://localhost:4318" });
    await sdk.ready;
    expect(patchedIntegrations.has("vercel-ai")).toBe(true);
  });

  it("an embed() inside struct.agent nests under the agent with its session", async () => {
    const { sdk, spanExporter } = await setup();
    const model = new MockEmbeddingModelV4({
      provider: "openai.embedding",
      modelId: "text-embedding-3-small",
      doEmbed: { embeddings: [[0.1, 0.2]], usage: { tokens: 3 }, warnings: [] },
    });
    await sdk.agent({ name: "rag", sessionId: "sess-rag" }, () =>
      embed({ model, value: "rainy", maxRetries: 0, experimental_telemetry: { functionId: "index" } })
    );
    const agent = one(spanExporter, "invoke_agent rag");
    const embeddings = spans(spanExporter, "embeddings");
    expect(embeddings.length).toBeGreaterThan(0);
    for (const span of embeddings) {
      expect(span.spanContext().traceId).toBe(agent.spanContext().traceId);
      expect(span.attributes["gen_ai.conversation.id"]).toBe("sess-rag");
    }
    expect(embeddings.some((s) => parentId(s) === agent.spanContext().spanId)).toBe(true);
    // ContentCaptureMode.None: neither the embedded text nor the vectors are recorded.
    const values = spanExporter.getFinishedSpans().flatMap((s) => Object.values(s.attributes).map(String));
    expect(values.some((v) => v.includes("rainy") || v.includes("0.1,0.2") || v.includes("[0.1"))).toBe(false);
  });

  it("concurrent calls in separate struct.agent sessions keep their own trees", async () => {
    const { sdk, spanExporter } = await setup();
    await Promise.all(
      ["s1", "s2", "s3"].map((session) => sdk.agent({ name: `outer-${session}`, sessionId: session }, () => run()))
    );
    const agents = new Map(spans(spanExporter, "invoke_agent").map((s) => [s.spanContext().spanId, s]));
    expect(agents.size).toBe(3);
    const children = [...spans(spanExporter, "chat"), ...spans(spanExporter, "execute_tool")];
    expect(children).toHaveLength(9);
    for (const span of children) {
      const parent = agents.get(parentId(span)!)!;
      expect(span.attributes["gen_ai.conversation.id"]).toBe(parent.attributes["gen_ai.conversation.id"]);
    }
  });

  it("a stream aborted after its first delta ends every started span exactly once, ERROR with error.type AbortError", async () => {
    const { sdk, spanExporter } = await setup();
    const lifecycle = trackLifecycle(sdk);
    const controller = new AbortController();
    let onAbort!: () => void;
    const aborted = new Promise<void>((resolve) => (onAbort = resolve));
    const result = streamText({
      model: streamingModel(true),
      prompt: "hi",
      abortSignal: controller.signal,
      onAbort: () => onAbort(),
      experimental_telemetry: { functionId: "w" },
    });
    const reader = result.textStream[Symbol.asyncIterator]();
    await reader.next();
    controller.abort();
    await aborted;
    await reader.return?.();
    expect([...lifecycle.started.values()].sort()).toEqual(["chat gpt-4.1-mini", "invoke_agent w"]);
    expect(lifecycle.open()).toEqual([]);
    expect(lifecycle.endedMoreThanOnce()).toEqual([]);
    for (const span of spanExporter.getFinishedSpans()) {
      expect(span.status.code, span.name).toBe(SpanStatusCode.ERROR);
      expect(span.attributes["error.type"], span.name).toBe("AbortError");
    }
  });

  it("a reader that stops early, then drains the result, ends every started span exactly once", async () => {
    const { sdk } = await setup();
    const lifecycle = trackLifecycle(sdk);
    const result = streamText({ model: streamingModel(), prompt: "hi", experimental_telemetry: { functionId: "w" } });
    for await (const _delta of result.textStream) break;
    await result.consumeStream();
    await result.text;
    expect(lifecycle.started.size).toBe(2);
    expect(lifecycle.open()).toEqual([]);
    expect(lifecycle.endedMoreThanOnce()).toEqual([]);
  });

  it("a call abandoned without an abort or a drain stays open, as the AI SDK leaves it", async () => {
    // Documented gap: the AI SDK finishes a stream only when its
    // result is consumed or aborted; telemetry follows the call.
    const { sdk } = await setup();
    const lifecycle = trackLifecycle(sdk);
    const result = streamText({ model: streamingModel(true), prompt: "hi", experimental_telemetry: { functionId: "w" } });
    for await (const _delta of result.textStream) break;
    await new Promise((r) => setTimeout(r, 20));
    expect(lifecycle.open()).toContain("invoke_agent w");
    expect(lifecycle.endedMoreThanOnce()).toEqual([]);
  });

  it("a running tool's span is remembered only until it ends, and the call-id tag is never exported", async () => {
    const { sdk, spanExporter } = await setup();
    const tracer = new StructTracer(sdk);
    const running = (tracer as unknown as { runningTools: Map<string, Span> }).runningTools;
    const span = tracer.startSpan("execute_tool lookup", {
      attributes: {
        "gen_ai.operation.name": "execute_tool",
        "gen_ai.tool.call.id": "call_9",
        "struct.internal.ai_sdk_call_id": "aitxt-1",
      },
    });
    expect(running.size).toBe(1);
    span.end();
    expect(running.size).toBe(0);
    expect("struct.internal.ai_sdk_call_id" in one(spanExporter, "execute_tool lookup").attributes).toBe(false);
  });

  it("writes made later from another context keep the initiating struct.agent's session and agent", async () => {
    const { sdk, spanExporter, logExporter } = await setup(ContentCaptureMode.EventOnly);
    let span!: Span;
    await sdk.agent({ name: "source", sessionId: "source-session" }, async () => {
      span = new StructTracer(sdk).startSpan("chat gpt-4.1-mini", {
        attributes: {
          "gen_ai.operation.name": "chat",
          "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: "hi" }] }]),
        },
      });
      // The stream is read, and finishes, in another request's context.
      await runInFreshContext(() =>
        sdk.agent({ name: "consumer", sessionId: "consumer-session" }, async () => {
          span.setAttribute("gen_ai.provider.name", "openai");
          span.setAttribute(
            "gen_ai.output.messages",
            JSON.stringify([{ role: "assistant", parts: [{ type: "text", content: "hello" }], finish_reason: "stop" }])
          );
          span.end();
        })
      );
    });
    const records = logExporter.getFinishedLogRecords();
    expect(records.map((r) => r.attributes["event.name"])).toEqual(["gen_ai.user.message", "gen_ai.choice"]);
    for (const record of records) expect(record.attributes["gen_ai.conversation.id"]).toBe("source-session");
    expect(one(spanExporter, "invoke_agent source").attributes["gen_ai.provider.name"]).toBe("openai");
    expect("gen_ai.provider.name" in one(spanExporter, "invoke_agent consumer").attributes).toBe(false);
  });

  it("a streamText started in one struct.agent and read in another keeps its own session", async () => {
    const { sdk, spanExporter, logExporter } = await setup(ContentCaptureMode.EventOnly);
    await sdk.agent({ name: "source", sessionId: "source-session" }, async () => {
      const result = streamText({ model: streamingModel(), prompt: "hi", experimental_telemetry: { functionId: "w" } });
      await runInFreshContext(() =>
        sdk.agent({ name: "consumer", sessionId: "consumer-session" }, async () => {
          let text = "";
          for await (const delta of result.textStream) text += delta;
          expect(text).toBe("Rainy");
        })
      );
    });
    expect(one(spanExporter, "chat").attributes["gen_ai.conversation.id"]).toBe("source-session");
    for (const record of logExporter.getFinishedLogRecords()) {
      expect(record.attributes["gen_ai.conversation.id"]).toBe("source-session");
    }
    expect("gen_ai.provider.name" in one(spanExporter, "invoke_agent consumer").attributes).toBe(false);
  });

  for (const insideAgent of [false, true]) {
    it(`a generateText inside an AI SDK tool nests under that tool without a host context manager${insideAgent ? ", inside struct.agent" : ""}`, async () => {
      const { sdk, spanExporter } = await setup();
      let calls = 0;
      const outer = new MockLanguageModelV4({
        provider: "openai.responses",
        modelId: "gpt-4.1-mini",
        doGenerate: async () => {
          calls += 1;
          return calls === 1
            ? generated([{ type: "tool-call", toolCallId: "call_1", toolName: "research", input: "{}" }], "tool-calls", { input: 1, cacheRead: 0, output: 1 }, "resp_1")
            : generated([{ type: "text", text: "Done." }], "stop", { input: 1, cacheRead: 0, output: 1 }, "resp_2");
        },
      });
      const research = tool({
        description: "Ask a second model.",
        inputSchema: z.object({}),
        execute: async () =>
          (await generateText({ model: answering("inner"), prompt: "inner", maxRetries: 0, experimental_telemetry: { functionId: "inner" } })).text,
      });
      const call = () =>
        generateText({ model: outer, prompt: "go", tools: { research }, stopWhen: stepCountIs(3), maxRetries: 0, experimental_telemetry: { functionId: "outer" } });
      if (insideAgent) await sdk.agent({ name: "support" }, call);
      else await call();

      const toolSpan = one(spanExporter, "execute_tool research");
      const inner = one(spanExporter, "invoke_agent inner");
      expect(parentId(inner)).toBe(toolSpan.spanContext().spanId);
      expect(inner.spanContext().traceId).toBe(toolSpan.spanContext().traceId);
      expect(parentId(one(spanExporter, "chat claude-haiku-4-5"))).toBe(inner.spanContext().spanId);
      expect(spans(spanExporter, "invoke_agent").map((s) => s.name).sort()).toEqual(
        insideAgent ? ["invoke_agent inner", "invoke_agent support"] : ["invoke_agent inner", "invoke_agent outer"]
      );
    });
  }
});

// Keep the Span import used for the throwing-tracer typing above.
export type _Span = Span;
