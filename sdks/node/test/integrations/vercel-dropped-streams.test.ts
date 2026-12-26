/**
 * An app can stop reading an answer from the AI SDK without telling it. A visitor leaves halfway, say.
 * The AI SDK never reports the end of such a call, so Struct ends it once Node has cleared the functions
 * that could still have reported it.
 */
import { setTimeout as wait } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { diag, SpanStatusCode } from "@opentelemetry/api";
import { hrTimeToMilliseconds } from "@opentelemetry/core";
import { InMemorySpanExporter, SimpleSpanProcessor, type ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { createUIMessageStream, createUIMessageStreamResponse, stepCountIs, streamText, tool } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { afterEach, describe, expect, it, vi } from "vitest";
import { z } from "zod";

import { StructSDK } from "../../src/core.js";
import { getIntegrationsState } from "../../src/global-state.js";
import { patchedIntegrations } from "../../src/integrations/index.js";
import { patch, unpatch } from "../../src/integrations/vercel-ai.js";

const { ERROR, OK, UNSET } = SpanStatusCode;
setFlagsFromString("--expose-gc");
const collectGarbage = runInNewContext("gc") as () => void;
const clearOften = async () => {
  for (let n = 0; n < 5; n++) {
    await wait(20);
    collectGarbage();
  }
};

const USAGE = {
  inputTokens: { total: 3, noCache: 3, cacheRead: 0, cacheWrite: 0 },
  outputTokens: { total: 2, text: 2, reasoning: 0 },
};
const FINISH = { type: "finish", finishReason: { unified: "stop", raw: "stop" }, usage: USAGE };
const answer = (pieces: number) => [
  { type: "text-start", id: "t" },
  ...Array.from({ length: pieces }, () => ({ type: "text-delta", id: "t", delta: "a piece " })),
  { type: "text-end", id: "t" },
  FINISH,
];
/** The AI SDK reads a few pieces ahead of the app, so a long answer stops halfway and a short one doesn't. */
const LONG = answer(60);
const SHORT = answer(9);

/** A model that starts to answer after 30 ms, and then sends a part every 1 ms. */
const answering = (...answers: object[][]) =>
  new MockLanguageModelV4({
    provider: "openai.responses",
    modelId: "gpt",
    doStream: async () => {
      await wait(30);
      const parts = [{ type: "stream-start", warnings: [] }, ...answers.shift()!];
      return {
        stream: new ReadableStream({
          async pull(controller) {
            await wait(1);
            const part = parts.shift();
            if (part) controller.enqueue(part as never);
            else controller.close();
          },
        }),
      };
    },
  });

const ask = (more = {}) =>
  streamText({ model: answering(LONG), prompt: "hi", onError: () => undefined, experimental_telemetry: { functionId: "shop" }, ...more });

const CALL = { type: "tool-call", toolCallId: "call_1", toolName: "get_weather", input: "{}" };
const askForTheWeather = (weather: Promise<string>, more = {}) =>
  ask({
    model: answering([CALL, { ...FINISH, finishReason: { unified: "tool-calls", raw: "tool_calls" } }], SHORT),
    tools: { get_weather: tool({ inputSchema: z.object({}), execute: () => weather }) },
    stopWhen: stepCountIs(2),
    ...more,
  });
/** All runs of Vercel's `WorkflowAgent` in a process have this call ID. */
const SAME_ID = { _internal: { generateCallId: () => "workflow-agent" } };

async function setUp() {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "app", endpoint: "http://localhost:4318", observations: false, instrumentations: {} });
  const exporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(exporter));
  await patch(sdk);
  type Calls = Map<string, { rootSpan: object }>;
  const { callStates, tracer } = (getIntegrationsState().vercelAi as { entry: { callStates: Calls; tracer: { calls: Calls } } }).entry;
  const spans = () => exporter.getFinishedSpans();
  const recorded = () => spans().map((span) => [span.name, span.status.code]);
  /** How many calls the AI SDK's integration and Struct's tracer still keep. */
  const kept = () => [callStates.size, tracer.calls.size];
  /** Clears memory until Struct has `count` spans, and nothing of the calls is left. */
  const cleared = (count: number) =>
    vi.waitFor(() => (collectGarbage(), expect(spans()).toHaveLength(count), expect(kept()).toEqual([0, 0])));
  /** The agent's span, as the AI SDK holds it while its only call is going on. */
  const agent = () => new WeakRef([...callStates.values()][0]!.rootSpan);
  return { sdk, spans, recorded, cleared, kept, agent };
}

const never = () => new Promise<never>(() => undefined);
const lasted = (span: ReadableSpan) => hrTimeToMilliseconds(span.endTime) - hrTimeToMilliseconds(span.startTime);
const visitOnce = async (response: Response) => {
  const visitor = response.body!.getReader();
  for (let n = 0; n < 3; n++) await visitor.read();
  await visitor.cancel();
};

afterEach(async () => {
  await unpatch();
  patchedIntegrations.clear();
});

describe("an answer that the app drops", () => {
  it.each<[string, (result: ReturnType<typeof ask>) => unknown]>([
    ["never reads it", () => wait(50)],
    ["leaves its loop", async ({ textStream }) => { for await (const _ of textStream) break; }],
    ["waits in its loop for a visitor who has left", async ({ textStream }) => {
      let got = 0;
      void (async () => { for await (const _ of textStream) if (++got === 3) await never(); })();
      await vi.waitFor(() => expect(got).toBe(3));
    }],
    ["answers with a Response, and the visitor leaves", (result) => visitOnce(result.toUIMessageStreamResponse())],
    ["merges it into another stream, and the visitor leaves", (result) =>
      visitOnce(createUIMessageStreamResponse({ stream: createUIMessageStream({ execute: ({ writer }) => writer.merge(result.toUIMessageStream()) }) }))],
  ])("is recorded when the app %s", async (_, drop) => {
    const { spans, recorded, cleared } = await setUp();
    await drop(ask());
    await wait(150);
    await cleared(2);
    expect(recorded()).toEqual([["chat gpt", UNSET], ["invoke_agent shop", UNSET]]);
    for (const span of spans()) {
      // Until the answer started: not until Node cleared it, or since the last thing before it.
      expect(lasted(span)).toBeGreaterThan(25);
      expect(lasted(span)).toBeLessThan(120);
      expect(span.attributes).not.toHaveProperty("gen_ai.usage.output_tokens");
    }
  });

  it("is recorded with its tokens when the AI SDK has read it to the end", async () => {
    const { spans, recorded, cleared } = await setUp();
    await visitOnce(ask({ model: answering(SHORT) }).toUIMessageStreamResponse());
    await wait(100);
    await cleared(2);
    expect(recorded()).toEqual([["chat gpt", OK], ["invoke_agent shop", UNSET]]);
    expect(spans()[0]!.attributes["gen_ai.usage.output_tokens"]).toBe(2);
  });

  const visitUntilTheTool = async (weather: Promise<string>) => {
    const visitor = askForTheWeather(weather).toUIMessageStreamResponse().body!.getReader();
    for (let got = ""; !got.includes("tool-input-available"); ) got += new TextDecoder().decode((await visitor.read()).value);
    await visitor.cancel();
  };

  it("is recorded with the tool that was still running", async () => {
    const { spans, recorded, cleared } = await setUp();
    let finish!: (weather: string) => void;
    await visitUntilTheTool(new Promise((resolve) => (finish = resolve)));
    await clearOften();
    expect(recorded()).toEqual([["chat gpt", OK]]);
    finish("rain");
    await cleared(3);
    expect(recorded()).toEqual([["chat gpt", OK], ["execute_tool get_weather", OK], ["invoke_agent shop", UNSET]]);
    const [, weather, agent] = spans();
    expect(hrTimeToMilliseconds(agent!.endTime) - hrTimeToMilliseconds(weather!.startTime)).toBeGreaterThan(50); // with the tool's end
  });

  it("is recorded with a tool that never ends", async () => {
    const { recorded, cleared } = await setUp();
    const warning = vi.spyOn(diag, "warn"); // OpenTelemetry warns about a span that ends before it starts
    await visitUntilTheTool(never());
    await cleared(3);
    expect(recorded()).toEqual([["chat gpt", OK], ["execute_tool get_weather", UNSET], ["invoke_agent shop", UNSET]]);
    expect(warning).not.toHaveBeenCalled();
    warning.mockRestore();
  });

  it("leaves the app's own agent span alone", async () => {
    const { sdk, spans, recorded, cleared } = await setUp();
    await sdk.agent({ name: "shop" }, async () => visitOnce(ask().toUIMessageStreamResponse()));
    await wait(100);
    await cleared(2);
    expect(recorded()).toEqual([["invoke_agent shop", OK], ["chat gpt", UNSET]]);
    expect(spans()[1]!.parentSpanContext?.spanId).toBe(spans()[0]!.spanContext().spanId);
  });
});

describe("an answer that the app still reads", () => {
  type Reports = Record<string, ((...event: unknown[]) => unknown) | undefined>;
  /** Stands in for another release of the AI SDK, which reads and holds Struct's functions in its own way. */
  const readBy = (hold: (struct: Reports, name: string) => unknown) => () => {
    const struct = (globalThis as unknown as { AI_SDK_TELEMETRY_INTEGRATIONS: Reports[] }).AI_SDK_TELEMETRY_INTEGRATIONS.at(-1)!;
    return { experimental_telemetry: { functionId: "shop", integrations: [new Proxy({}, { get: (_, name: string) => hold(struct, name) })] } };
  };

  it.each<[string, () => object]>([
    ["", () => ({})],
    [", if the AI SDK reads Struct's functions only when it reports", readBy((struct, name) => (...event: unknown[]) => struct[name]?.(...event))],
    [", if the AI SDK lets go of a function once it has called it", readBy((struct, name) => {
      let report = struct[name];
      return (...event: unknown[]) => {
        const reported = report?.(...event);
        if (name === "onStart") report = undefined;
        return reported;
      };
    })],
  ])("isn't taken for a dropped one while the app reads it%s", async (_, telemetry) => {
    const { spans, recorded } = await setUp();
    const { textStream } = ask(telemetry());
    await ask({ model: answering(SHORT), ...telemetry() }).consumeStream(); // a second call, begun after this one
    let pieces = 0;
    for await (const _ of textStream) {
      if (++pieces % 10 === 0) collectGarbage();
      await wait(1);
    }
    expect(pieces).toBe(60);
    const whole = [["chat gpt", OK], ["invoke_agent shop", OK]];
    expect(recorded()).toEqual([...whole, ...whole]);
    expect(spans()[2]!.attributes["gen_ai.usage.output_tokens"]).toBe(2);
  });

  it("isn't taken for a dropped one while a tool runs", async () => {
    const { recorded } = await setUp();
    let finish!: (weather: string) => void;
    const running = new Promise<string>((resolve) => (finish = resolve));
    const reading = askForTheWeather(running).consumeStream();
    await clearOften();
    expect(recorded()).toEqual([["chat gpt", OK]]);
    finish("rain");
    await reading;
    expect(recorded()).toEqual([["chat gpt", OK], ["execute_tool get_weather", OK], ["chat gpt", OK], ["invoke_agent shop", OK]]);
  });

  it.each<[string, () => Promise<unknown>, SpanStatusCode]>([
    ["has read", () => ask({ model: answering(SHORT), ...SAME_ID }).consumeStream(), OK],
    ["has dropped", () => visitOnce(ask(SAME_ID).toUIMessageStreamResponse()), UNSET],
  ])("isn't taken for an earlier one with the same ID that the app %s", async (_, askEarlier, status) => {
    const { recorded, cleared } = await setUp();
    await askEarlier();
    let finish!: (weather: string) => void;
    const reading = askForTheWeather(new Promise((resolve) => (finish = resolve)), SAME_ID).consumeStream();
    await clearOften();
    // The earlier call, and this one's first answer
    expect(recorded().sort()).toEqual([["chat gpt", status], ["chat gpt", OK], ["invoke_agent shop", status]]);
    finish("rain");
    await reading;
    await cleared(6);
    expect(recorded().slice(3)).toEqual([["execute_tool get_weather", OK], ["chat gpt", OK], ["invoke_agent shop", OK]]);
  });
});

it("leaves memory as soon as Node clears it once the call has ended", async () => {
  const { agent } = await setUp();
  const reading = ask({ model: answering(SHORT) }).consumeStream();
  await wait(20);
  const span = agent();
  await reading;
  await wait(50);
  collectGarbage();
  expect(span.deref()).toBeUndefined();
});

describe("a call that the AI SDK ends without its model call", () => {
  const failing = () => ask({ model: answering([...LONG.slice(0, 5), { type: "error", error: new Error("overloaded") }]) }).consumeStream();

  it("ends the model call as failed when the provider reports an error halfway", async () => {
    const { spans, recorded, kept } = await setUp();
    await failing();
    expect(kept()).toEqual([0, 0]);
    expect(recorded()).toEqual([["chat gpt", ERROR], ["invoke_agent shop", ERROR]]);
    expect(spans().map((span) => span.attributes["error.type"])).toEqual(["_OTHER", "_OTHER"]);
  });

  it("does the same inside the app's own agent span", async () => {
    const { sdk, spans } = await setUp();
    await sdk.agent({ name: "shop" }, failing);
    expect(spans().find((span) => span.name === "chat gpt")?.status.code).toBe(ERROR);
  });
});
