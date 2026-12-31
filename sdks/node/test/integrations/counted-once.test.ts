/**
 * Model calls that another library records too. Struct counts its own record, and its copy of the other
 * one goes without the labels it counts by. The app's other tools get both records as they were made.
 */
import { createRequire } from "node:module";

import { context, propagation, SpanStatusCode, trace, TraceFlags, type Attributes } from "@opentelemetry/api";
import {
  AlwaysOnSampler, InMemorySpanExporter, SimpleSpanProcessor, type ReadableSpan, type SpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import OpenAI from "openai";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK, type InitOptions } from "../../src/core.js";
import { getGlobalState } from "../../src/global-state.js";
import { patch as patchAnthropic, patchCopy, unpatch as unpatchAnthropic } from "../../src/integrations/anthropic.js";
import { patch as patchOpenAI, unpatch as unpatchOpenAI } from "../../src/integrations/openai.js";
import { structSpanProcessor } from "../../src/otel-factories.js";
import { decodeTraces, OtlpSink } from "../helpers/otlp-sink.js";

const newest = createRequire(import.meta.url)("anthropic-v1");
const originalCreate = newest.Anthropic.Messages.prototype.create;

const LABELS = /^gen_ai\.(operation\.name|provider\.name|request\.model|response\.model|usage\.)/;
const counted = { "gen_ai.operation.name": "chat", "gen_ai.request.model": "model-x" };
const tokens = { "gen_ai.usage.input_tokens": 11, "gen_ai.usage.output_tokens": 7 };

let sink: OtlpSink;
let sdk: StructSDK;
/** The app's own OpenTelemetry, which sends to Struct and to another tool. */
let app: NodeTracerProvider;
let otherTool: InMemorySpanExporter;

function startApp(processors: SpanProcessor[] = [toStruct()]): void {
  otherTool = new InMemorySpanExporter();
  app = new NodeTracerProvider({
    sampler: new AlwaysOnSampler(),
    spanProcessors: [new SimpleSpanProcessor(otherTool), ...processors],
  });
  app.register();
}

const toStruct = (ingestKey = "pk-test") => structSpanProcessor({ ingestKey, endpoint: sink.endpoint });

async function restartApp(processors: SpanProcessor[]): Promise<void> {
  await app.shutdown();
  trace.disable();
  startApp(processors);
}

const ignoring: SpanProcessor = { onStart() {}, onEnd() {}, forceFlush: async () => {}, shutdown: async () => {} };
/** The app's own processor in front of Struct's. It decides what Struct gets when a span ends. */
function inFront(onEnd: (span: ReadableSpan, next: SpanProcessor) => void): SpanProcessor {
  const next = toStruct();
  const [onStart, forceFlush, shutdown] = [next.onStart, next.forceFlush, next.shutdown].map((method) => method.bind(next));
  return { onStart, onEnd: (span) => onEnd(span, next), forceFlush, shutdown } as SpanProcessor;
}

async function startStruct(options: Partial<InitOptions> = {}): Promise<void> {
  sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "checkout", endpoint: sink.endpoint, ...options });
  await sdk.ready;
  await patchAnthropic(sdk);
  patchCopy(sdk, newest);
  await patchOpenAI(sdk);
}

/** Struct's own records go through the app's OpenTelemetry too. */
async function shareApp(options: Partial<InitOptions> = {}): Promise<void> {
  await sdk.shutdown();
  await startStruct({ tracerProvider: app, ...options });
}

beforeEach(async () => {
  sink = await OtlpSink.start();
  startApp();
  await startStruct();
});

afterEach(async () => {
  await unpatchOpenAI();
  await sdk.shutdown();
  await app.shutdown();
  for (const api of [trace, context, propagation]) api.disable();
  await sink.close();
});

const isCall = (span: { attributes: Attributes }): boolean => span.attributes["gen_ai.operation.name"] === "chat";

/** What a workspace has received: Struct's own records, and its copies of the other library's. */
async function received(ingestKey = "pk-test") {
  await app.forceFlush();
  await sdk.flush();
  const all = sink
    .to("/v1/traces")
    .filter((request) => request.headers["x-struct-ingest-key"] === ingestKey)
    .flatMap((request) => decodeTraces(request.body))
    .flatMap(({ scope, items }) => items.map((span) => ({ ...span, scope })));
  const ofStruct = (span: { scope: string }) => span.scope.startsWith("struct-sdk");
  return {
    own: all.filter(ofStruct),
    copies: all.filter((span) => !ofStruct(span)),
    calls: all.filter(isCall),
  };
}

const answer = { id: "answer_1", model: "answered", role: "assistant", stop_reason: "end_turn", stop_sequence: null };

/** Answers every request with as many input tokens as its `max_tokens` and 7 output tokens, streamed when it asks for that. */
const fetch = (async (url: unknown, init?: RequestInit) => {
  const { max_tokens: input_tokens = 11, stream } = JSON.parse(String(init?.body));
  const usage = { input_tokens, output_tokens: 7 };
  if (String(url).endsWith("/responses")) {
    const content = [{ type: "output_text", text: "Hi", annotations: [] }];
    const output = [{ type: "message", id: "msg_1", role: "assistant", status: "completed", content }];
    return Response.json({ ...answer, object: "response", status: "completed", output, usage });
  }
  const message = { ...answer, type: "message", content: [{ type: "text", text: "Hi" }], usage };
  if (!stream) return Response.json(message);
  const events = [
    { type: "message_start", message: { ...message, content: [], stop_reason: null, usage: { ...usage, output_tokens: 1 } } },
    { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
    { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hi" } },
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 } },
    { type: "message_stop" },
  ];
  const sent = events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join("");
  return new Response(sent, { headers: { "content-type": "text/event-stream" } });
}) as typeof globalThis.fetch;

const refuse = async () => Response.json({}, { status: 400 });
/** The server ends each stream after `count` events, with HTTP 200. */
const cutOffAfter = (count: number): typeof fetch => async (...request) => {
  const events = (await (await fetch(...request)).text()).split(/(?<=\n\n)/);
  return new Response(events.slice(0, count).join(""), { headers: { "content-type": "text/event-stream" } });
};

const params = { model: "model-x", max_tokens: 11, messages: [{ role: "user" as const, content: "hi" }] };
/** Anthropic's current package, which records its calls when an app has OpenTelemetry on. */
const claude = (answers = fetch): any => new newest.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch: answers });
const readAll = async (stream: any): Promise<void> => {
  for await (const _ of await stream);
};
const streams: Record<string, (client: any) => Promise<void>> = {
  "messages.create({ stream: true })": (client) => readAll(client.messages.create({ ...params, stream: true })),
  "messages.stream()": (client) => readAll(client.messages.stream(params)),
};
/** A promise, and what resolves it. */
const gate = (): [Promise<void>, () => void] => {
  let open!: () => void;
  return [new Promise((resolve) => (open = resolve)), open];
};

/** Struct follows the caller's choice not to sample, and the app's own tracing records everything. */
const unsampled = <T>(work: () => T): T => {
  const caller = { traceId: "1".repeat(32), spanId: "1".repeat(16), traceFlags: TraceFlags.NONE };
  return context.with(trace.setSpanContext(context.active(), caller), work);
};

/** As OpenTelemetry's tracing of OpenAI does it: a record that is open around the call. */
const openaiTraced = (call: (client: OpenAI) => Promise<unknown>, model = "model-x"): Promise<void> =>
  trace
    .getTracer("@opentelemetry/instrumentation-openai")
    .startActiveSpan("chat", { attributes: { ...counted, "gen_ai.request.model": model } }, async (span) => {
      await call(new OpenAI({ apiKey: "test-key", maxRetries: 0, fetch })).catch(() => undefined);
      span.setAttributes(tokens).end();
    });

const recordedBy = (library: string, requested = "model-x"): void => {
  const attributes = { ...counted, ...tokens, "gen_ai.request.model": requested, "gen_ai.response.model": "answered" };
  trace.getTracer(library).startSpan("chat model-x", { attributes }).end();
};

const underWay: Record<string, () => Promise<() => Promise<unknown>>> = {
  "messages.create()": async () => {
    const [until, finish] = gate();
    const call = claude(async (...request) => (await until, fetch(...request))).messages.create(params);
    return () => (finish(), call);
  },
  "messages.stream()": async () => {
    const reader = claude().messages.stream(params)[Symbol.asyncIterator]();
    await reader.next();
    return () => readAll({ [Symbol.asyncIterator]: () => reader });
  },
};

describe("a model call that another library records too", () => {
  it.each(["model-y", "model-x"])("counts the stream and a listener request to %s once each", async (model) => {
    const { messages } = claude();
    const stream = messages.stream(params);
    const listener = new Promise((resolve) => stream.once("text", () =>
      resolve(messages.create({ ...params, model, max_tokens: 30 }))
    ));
    await stream.done();
    await listener;
    const { calls, copies } = await received();
    expect(calls.map((s) => s.scope)).toEqual(["struct-sdk-anthropic", "struct-sdk-anthropic"]);
    expect(calls.map(({ attributes }) => attributes)).toEqual(expect.arrayContaining([
      expect.objectContaining({ ...counted, ...tokens }),
      expect.objectContaining({ ...counted, ...tokens, "gen_ai.request.model": model, "gen_ai.usage.input_tokens": 30 }),
    ]));
    const original = otherTool.getFinishedSpans().filter(isCall);
    expect(original).toHaveLength(2);
    expect(copies.map((s) => s.spanId).sort()).toEqual(original.map((s) => s.spanContext().spanId).sort());
    for (const span of copies) expect(Object.keys(span.attributes).some((k) => LABELS.test(k))).toBe(false);
  });

  it("keeps Anthropic's only record of a listener request to the same model", async () => {
    const { messages } = claude();
    const stream = messages.stream(params);
    const listener = new Promise((resolve) => stream.once("text", () =>
      resolve(originalCreate.call(messages, { ...params, max_tokens: 30 }))
    ));
    await stream.done();
    await listener;
    const { calls, copies } = await received();
    expect(calls).toHaveLength(2);
    expect(calls.map(({ attributes }) => attributes)).toEqual(expect.arrayContaining([
      expect.objectContaining({ ...counted, ...tokens }),
      expect.objectContaining({ ...counted, ...tokens, "gen_ai.usage.input_tokens": 30 }),
    ]));
    const original = otherTool.getFinishedSpans().filter(isCall);
    expect(original).toHaveLength(2);
    expect(copies.map((s) => s.spanId).sort()).toEqual(original.map((s) => s.spanContext().spanId).sort());
    expect(copies.filter(isCall).map((s) => s.attributes["gen_ai.usage.input_tokens"])).toEqual([30]);
    for (const span of copies.filter((s) => !isCall(s))) expect(Object.keys(span.attributes).some((k) => LABELS.test(k))).toBe(false);
  });

  it.each<[string, () => Promise<unknown>]>([
    ["messages.create()", () => claude().messages.create(params)],
    ...Object.entries(streams).map(([name, call]): [string, () => Promise<unknown>] => [name, () => call(claude())]),
    ["OpenAI's responses.create()", () => openaiTraced((client) => client.responses.create({ model: "model-x", input: "hi" }))],
  ])("counts once: %s", async (_call, make) => {
    await make();
    const { calls, copies } = await received();
    expect(calls).toHaveLength(1);
    expect(calls[0]!.scope).toMatch(/^struct-sdk-/);
    expect(calls[0]!.attributes).toMatchObject({ ...counted, ...tokens, "gen_ai.response.model": "answered" });

    const [made, ...more] = otherTool.getFinishedSpans().filter(isCall);
    expect(more).toEqual([]);
    expect(made!.attributes).toMatchObject({ "gen_ai.operation.name": "chat", ...tokens });
    const copy = copies.find((span) => span.spanId === made!.spanContext().spanId);
    expect(Object.keys(copy!.attributes).sort()).toEqual(Object.keys(made!.attributes).filter((key) => !LABELS.test(key)).sort());
  });

  it("counts a stream the app leaves early once, with the tokens so far", async () => {
    for await (const event of claude().messages.stream(params)) if (event.type === "content_block_delta") break;
    const { calls } = await received();
    expect(calls.map((span) => span.attributes)).toMatchObject([{ ...tokens, "gen_ai.usage.output_tokens": 1 }]);
  });

  it.each(["stream", "create"])("distinguishes leaving messages.%s from cancelling it", async (method) => {
    for (const cancel of [false, true]) {
      const client = claude();
      const stream = method === "stream" ? client.messages.stream(params) : await client.messages.create({ ...params, stream: true });
      for await (const event of stream) if (event.type === "content_block_delta") {
        if (cancel) stream.controller.abort();
        break;
      }
    }
    const { calls } = await received();
    expect(calls.map((s) => [s.statusCode, s.attributes["error.type"]])).toEqual([
      [SpanStatusCode.OK, undefined], [SpanStatusCode.ERROR, expect.any(String)],
    ]);
  });

  it("leaves a raw response unread and counts later usage even after another destination closes", async () => {
    const first = toStruct();
    await restartApp([first, toStruct("pk-second")]);
    await shareApp();
    const state = getGlobalState().modelCalls as { due: Map<unknown, { record: { senders: unknown[] } }> };
    const price = { "gen_ai.usage.cost": 0.01 };
    await trace.getTracer("my-app").startActiveSpan("ask", { attributes: price }, async (span) => {
      span.setAttributes(counted);
      const client = new OpenAI({ apiKey: "test-key", fetch });
      const raw = await client.responses.create({ model: "model-x", input: "hi" }).asResponse();
      await expect.poll(async () => (await received()).own.length).toBe(1);
      expect((await received()).calls).toHaveLength(0);
      await first.shutdown();
      expect(state.due.get(span.spanContext())?.record.senders).toHaveLength(1);
      expect(raw.bodyUsed).toBe(false);
      const { usage } = await raw.json() as { usage: { input_tokens: number; output_tokens: number } };
      span.setAttributes({ "gen_ai.usage.input_tokens": usage.input_tokens, "gen_ai.usage.output_tokens": usage.output_tokens }).end();
      expect(state.due.has(span.spanContext())).toBe(false);
    });
    const { calls, own } = await received("pk-second");
    expect(calls.map((s) => s.attributes)).toMatchObject([{ ...counted, ...tokens, ...price }]);
    expect(own[0]!.attributes["gen_ai.usage.cost"]).toBeUndefined();
    expect((await received()).calls.map((s) => s.attributes)).toEqual([counted]);
  });

  it.each([
    ["no identifiers", ["", ""], 11],
    ["the same response", ["answer_1", "answer_1"], 11],
    ["an unmarked repeat", ["answer_1", ""], 11],
    ["another response before Struct's", ["answer_2"], 22],
    ["distinct responses", ["answer_1", "answer_2", "answer_2", ""], 22],
  ] as const)("takes the higher counts for repeated reports: %s", async (_what, ids, input) => {
    await claude(async (...request) => {
      for (const id of ids) {
        const attributes = { ...counted, ...tokens, ...(id && { "gen_ai.response.id": id }) };
        trace.getTracer("my-app").startSpan("ask", { attributes }).end();
      }
      return fetch(...request);
    }).messages.create(params);
    expect((await received()).calls.map((s) => s.attributes)).toMatchObject([
      { "gen_ai.usage.input_tokens": input, "gen_ai.usage.output_tokens": input === 11 ? 7 : 14 },
    ]);
  });

  it.each(["before Struct's", "after Struct's", "after a cut-off stream"])("keeps prices on the app's record when it ends %s", async (when) => {
    const custom = {
      "gen_ai.usage.cost": 0.01,
      "struct.cost_usd": 0.02,
      "app.cost": 0.03,
      "gen_ai.usage.images": 4,
      "gen_ai.usage.custom_tokens": 5,
      "gen_ai.usage.currency": "USD",
    };
    const partial = when === "after a cut-off stream";
    const first = when === "before Struct's";
    const usage = {
      "gen_ai.usage.input_tokens": 13,
      "gen_ai.usage.output_tokens": partial ? 1 : 8,
      "gen_ai.usage.cache_read.input_tokens": 3,
      "gen_ai.usage.cache_write.input_tokens": 2,
      "gen_ai.usage.reasoning.output_tokens": 1,
    };
    const attributes = { ...counted, ...usage, ...custom };
    const tracer = trace.getTracer("my-app");
    if (first) {
      await claude(async (...request) => {
        tracer.startSpan("ask", { attributes }).end();
        return fetch(...request);
      }).messages.create(params);
    } else {
      await tracer.startActiveSpan("ask", { attributes }, async (span) => {
        if (partial) await readAll(claude(cutOffAfter(1)).messages.create({ ...params, stream: true }));
        else await claude().messages.create(params);
        span.end();
      });
    }
    const { calls, copies } = await received();
    expect(calls).toHaveLength(1);
    expect(calls[0]!.statusCode).toBe(partial ? SpanStatusCode.ERROR : SpanStatusCode.OK);
    const expected = first ? { ...usage, "gen_ai.usage.cache_creation.input_tokens": 2 }
      : { ...tokens, "gen_ai.usage.output_tokens": partial ? 1 : 7 };
    expect(calls[0]!.attributes).toMatchObject(expected);
    for (const key of Object.keys(custom)) expect(calls[0]!.attributes).not.toHaveProperty([key]);
    expect(copies.find((span) => span.name === "ask")!.attributes).toEqual(custom);
    expect(otherTool.getFinishedSpans().find((span) => span.name === "ask")!.attributes).toEqual(attributes);
  });

  it.each<[string, () => Promise<unknown>]>([
    ["Struct's Anthropic integration is off", async () => {
      await unpatchAnthropic();
      await claude().messages.create(params);
    }],
    ["Struct's own record isn't sampled", () => unsampled(() => claude().messages.create(params))],
    ["Struct doesn't record that kind of call", () =>
      openaiTraced((client) => client.chat.completions.create({ model: "model-x", messages: [] }))],
  ])("keeps the other record as it is when %s", async (_reason, make) => {
    await make();
    const { own, calls } = await received();
    expect(own).toEqual([]);
    expect(calls.map((span) => span.attributes)).toMatchObject([{ ...counted, ...tokens }]);
  });

  const hidden = { "gen_ai.input.messages": "hidden", "gen_ai.conversation.id": "hidden" };
  const changedCopies = ({ left = "", held = false } = {}) => {
    const waiting: ReadableSpan[] = [];
    return [inFront((span, next) => {
      const copy = Object.assign(Object.create(Object.getPrototypeOf(span)), span, { attributes: { ...span.attributes, ...hidden } });
      if (span.name !== left) waiting.push(copy);
      if (!held || !span.parentSpanContext) for (const one of waiting.splice(0)) next.onEnd(one);
    })];
  };
  it.each<[string, { records: number; failed: number }, () => SpanProcessor[]]>([
    ["hands Struct changed copies", { records: 7, failed: 2 }, () => changedCopies()],
    ["hands them over once their trace is complete", { records: 7, failed: 2 }, () => changedCopies({ held: true })],
    ["leaves out Anthropic's records", { records: 4, failed: 1 }, () => changedCopies({ left: "anthropic.messages.create" })],
    ["leaves out Struct's records", { records: 7, failed: 2 }, () => changedCopies({ left: "chat model-x" })],
    ["changes records that Struct has already got", { records: 7, failed: 2 }, () =>
      [toStruct(), { ...ignoring, onEnd: (span) => void Object.assign(span.attributes, hidden) }]],
  ])("counts once and sends nothing that the app hides, when its own processor %s", async (_how, { records, failed }, processors) => {
    await restartApp(processors());
    await shareApp({ contentCapture: ContentCaptureMode.SpanOnly });
    await sdk.agent({ name: "planner", sessionId: "s-1" }, async () => {
      await claude().messages.create(params);
      for (const server of [refuse, cutOffAfter(1)])
        await readAll(claude(server).messages.create({ ...params, stream: true })).catch(() => undefined);
    });
    await app.shutdown();
    const { own, copies, calls } = await received();
    expect(calls.map((span) => span.attributes["gen_ai.usage.input_tokens"] ?? 0).sort()).toEqual([0, 11, 11]);
    expect(calls.filter((span) => span.statusCode === SpanStatusCode.ERROR)).toHaveLength(failed);
    const all = [...own, ...copies].map((span) => span.attributes);
    expect(all).toHaveLength(records);
    if (_how === "leaves out Struct's records") {
      expect(calls).toHaveLength(3);
      for (const span of calls) expect(Object.keys(span.attributes).every((key) => LABELS.test(key) || key === "error.type")).toBe(true);
    }
    for (const key of Object.keys(hidden)) expect(new Set(all.flatMap((attributes) => attributes[key] ?? []))).toEqual(new Set(["hidden"]));
  });

  it("keeps Anthropic's record of a tool runner, which Struct doesn't make one of", async () => {
    await claude().beta.messages.toolRunner({ ...params, tools: [] });
    const [runner] = (await received()).copies.filter((span) => span.name === "anthropic.messages.tool_runner");
    expect(runner!.attributes).toMatchObject({ "gen_ai.operation.name": "invoke_agent", "gen_ai.request.model": "model-x" });
  });

  it.each<[string, () => Promise<unknown>]>([
    ["around Struct's", () => openaiTraced((client) => client.responses.create({ model: "model-x", input: "hi" }), "model-y")],
    ["during Struct's", () => claude(async (...request) => {
      recordedBy("my-app", "model-y");
      return fetch(...request);
    }).messages.create(params)],
  ])("keeps the record of a call to another model %s", async (_place, make) => {
    await make();
    const models = (await received()).calls.map((span) => span.attributes["gen_ai.request.model"]);
    expect(models.sort()).toEqual(["model-x", "model-y"]);
  });

  it.each<[string, () => Promise<unknown>]>([
    ["messages.create()", () => claude().messages.create(params)],
    ["messages.stream()", () => readAll(claude().messages.stream(params))],
  ])("counts a call once that the app's own code records too: %s", async (_call, make) => {
    const others = { "app.team": "checkout", "app.cost": 0.01 };
    await trace.getTracer("my-app").startActiveSpan("ask", { attributes: { ...counted, ...others } }, async (span) => {
      await make();
      span.setAttributes(tokens).end();
    });
    const { calls, copies } = await received();
    expect(calls.map((span) => span.scope)).toEqual([expect.stringMatching(/^struct-sdk-/)]);
    expect(copies.find((span) => span.name === "ask")!.attributes).toEqual(others);
    const made = otherTool.getFinishedSpans().find((span) => span.name === "ask");
    expect(made!.attributes).toEqual({ ...counted, ...tokens, ...others });
  });

  it("keeps a record as it is that the app's own code makes after the call", async () => {
    await claude().messages.create(params);
    recordedBy("my-app");
    const { calls } = await received();
    expect(calls.map((span) => span.scope).sort()).toEqual(["my-app", "struct-sdk-anthropic"]);
    const made = otherTool.getFinishedSpans().find((span) => span.instrumentationScope.name === "my-app");
    expect(calls.find((span) => span.scope === "my-app")!.attributes).toEqual(made!.attributes);
  });

  it("never takes a label off a record of Struct's own, even one that is open around another", async () => {
    const attributes = { ...counted, ...tokens };
    await trace.getTracer("struct-sdk-langchain").startActiveSpan("chat model-x", { attributes }, async (span) => {
      await claude().messages.create(params);
      span.end();
    });
    const scopes = (await received()).calls.map((span) => span.scope);
    expect(scopes.sort()).toEqual(["struct-sdk-anthropic", "struct-sdk-langchain"]);
  });

  it.each(Object.entries(streams))("shows an answer that the server cuts off as one failed call: %s", async (_name, call) => {
    for (const events of [0, 1]) await call(claude(cutOffAfter(events))).catch(() => undefined);
    const { calls } = await received();
    expect(calls.map((span) => [span.statusCode, span.attributes["gen_ai.usage.input_tokens"]])).toEqual([
      [SpanStatusCode.ERROR, undefined],
      [SpanStatusCode.ERROR, 11],
    ]);
    for (const span of calls) expect(span.statusMessage).toBe(span.attributes["error.type"]); // never the error's text
  });

  it.each(Object.entries(underWay))("counts a call once that ends after struct.shutdown(): %s", async (_call, start) => {
    const finish = await start();
    await sdk.shutdown();
    await finish();
    expect((await received()).calls.map((span) => span.attributes)).toMatchObject([tokens]);
  });

  it.each([
    ["the second gets only the app's own records", false],
    ["both get all records, until the app's OpenTelemetry stops", true],
  ])("counts a call once in each of two workspaces: %s", async (_what, shared) => {
    await restartApp([toStruct(), toStruct("pk-second")]);
    if (shared) await shareApp();
    const client = shared ? claude(async (...request) => {
      recordedBy("my-app");
      await app.shutdown();
      return fetch(...request);
    }) : claude();
    await client.messages.create(params);
    for (const workspace of ["pk-test", "pk-second"])
      expect((await received(workspace)).calls.map((span) => span.attributes)).toMatchObject([tokens]);
  });
});
