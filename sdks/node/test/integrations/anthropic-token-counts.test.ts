import { createRequire } from "node:module";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import Anthropic from "@anthropic-ai/sdk";
import { ChatAnthropic } from "@langchain/anthropic";
import { InMemoryCache } from "@langchain/core/caches";
import { SpanStatusCode, type AttributeValue } from "@opentelemetry/api";
import { BasicTracerProvider, type ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { beforeAll, describe, expect, it, vi } from "vitest";

import { runWithContext } from "../../src/context.js";
import { patchCopy, unpatch } from "../../src/integrations/anthropic.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";

type Usage = Record<string, unknown>;
type Event = { type: string } & Record<string, unknown>;

const params = {
  model: "claude-x",
  max_tokens: 64,
  messages: [{ role: "user" as const, content: "hi" }],
};

const message = {
  id: "msg_counts",
  type: "message",
  role: "assistant",
  model: "claude-x",
  content: [{ type: "text", text: "Hello there" }],
  stop_reason: "end_turn",
  stop_sequence: null,
};

const opening: Event[] = [
  {
    type: "message_start",
    message: {
      ...message,
      content: [],
      stop_reason: null,
      usage: { input_tokens: 11, output_tokens: 1 },
    },
  },
  { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
  { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hello there" } },
];

const whole = (usage: Usage): Event[] => [
  ...opening,
  { type: "content_block_stop", index: 0 },
  { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage },
  { type: "message_stop" },
];

/** Answers one call. `hold` sends a ping and leaves the response open until the client aborts it. */
function answering(answer: Event[] | Usage, { hold = false } = {}) {
  const respond = (signal?: AbortSignal | null): Response => {
    if (!Array.isArray(answer)) return Response.json({ ...message, usage: answer });
    const events = hold ? [...answer, { type: "ping" }] : [...answer];
    const body = new ReadableStream({
      start(controller) {
        signal?.addEventListener("abort", () =>
          controller.error(new DOMException("This operation was aborted", "AbortError"))
        );
      },
      pull(controller) {
        const event = events.shift();
        if (event) {
          controller.enqueue(
            new TextEncoder().encode(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
          );
          return undefined;
        }
        if (hold) return new Promise<void>(() => {});
        controller.close();
        return undefined;
      },
    });
    return new Response(body, { headers: { "content-type": "text/event-stream" } });
  };
  return { fetch: (async (_url: unknown, init?: RequestInit) => respond(init?.signal)) as never };
}

const clientFor = (...answer: Parameters<typeof answering>): Anthropic =>
  new Anthropic({ apiKey: "test-key", maxRetries: 0, ...answering(...answer) });

const counts = (span: ReadableSpan): Record<string, AttributeValue | undefined> => ({
  input: getAttr(span, "gen_ai.usage.input_tokens") as AttributeValue | undefined,
  output: getAttr(span, "gen_ai.usage.output_tokens") as AttributeValue | undefined,
});

const fallback = {
  input_tokens: 11,
  output_tokens: 7,
  iterations: [
    { type: "message", model: "claude-declined", input_tokens: 5, output_tokens: 0, cache_read_input_tokens: 2, cache_creation_input_tokens: 0 },
    { type: "fallback_message", model: "claude-x", input_tokens: 11, output_tokens: 7, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 },
  ],
};

const load = createRequire(import.meta.url);
const newest = load("anthropic-v1");
beforeAll(async () => {
  patchCopy((await setupBoth()).sdk, newest);
});

/** The newest package's beta methods, over the same answers as `client`. */
const beta = ({ fetch }: any, options = {}): any =>
  new newest.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch, ...options }).beta.messages;

const firstOf = async (runner: AsyncIterable<any>) => (await runner[Symbol.asyncIterator]().next()).value;

const streams: Record<string, (client: Anthropic) => any> = {
  "create({ stream: true })": (client) => client.messages.create({ ...params, stream: true }),
  "stream()": (client) => client.messages.stream(params),
  "thread().stream()": (client) =>
    beta(client).thread({ model: params.model, max_tokens: 64 }).stream(params.messages),
  "toolRunner({ stream: true })": (client) =>
    firstOf(beta(client).toolRunner({ ...params, tools: [], stream: true })),
  "toolRunner({ runToolsEagerly: true })": (client) =>
    firstOf(beta(client).toolRunner({ ...params, tools: [], stream: true, runToolsEagerly: true })),
};

describe("Anthropic token counts — whole responses", () => {
  it("adds up every attempt when a fallback model answers", async () => {
    const { spanExporter } = await setupBoth();
    await clientFor(fallback).messages.create(params);
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(counts(span)).toEqual({ input: 5 + 2 + 11, output: 7 });
    expect(getAttr(span, "gen_ai.usage.cache_read.input_tokens")).toBe(2);
  });

  it("records thinking tokens as part of the output", async () => {
    const { spanExporter } = await setupBoth();
    await clientFor({ input_tokens: 11, output_tokens: 7, output_tokens_details: { thinking_tokens: 3 } }).messages.create(params);
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(counts(span)).toEqual({ input: 11, output: 7 });
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBe(3);
  });

  it("leaves thinking tokens out when there are none", async () => {
    const { spanExporter } = await setupBoth();
    await clientFor({ input_tokens: 11, output_tokens: 7, output_tokens_details: { thinking_tokens: 0 } }).messages.create(params);
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBeUndefined();
  });
});

describe.each(Object.entries(streams))("Anthropic token counts — %s", (_form, open) => {
  it("uses the last counts Anthropic sends", async () => {
    const { spanExporter } = await setupBoth();
    const final = { input_tokens: 40, cache_read_input_tokens: 3, cache_creation_input_tokens: 5, output_tokens: 7 };
    for await (const _ of await open(clientFor(whole(final))));
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(counts(spans[0])).toEqual({ input: 40 + 3 + 5, output: 7 });
    expect(getAttr(spans[0], "gen_ai.usage.cache_read.input_tokens")).toBe(3);
    expect(getAttr(spans[0], "gen_ai.usage.cache_creation.input_tokens")).toBe(5);
  });

  it("keeps the opening input count when the last event has none", async () => {
    const { spanExporter } = await setupBoth();
    for await (const _ of await open(clientFor(whole({ input_tokens: null, output_tokens: 7 }))));
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(counts(span)).toEqual({ input: 11, output: 7 });
  });

  it("adds up every attempt and records thinking tokens", async () => {
    const { spanExporter } = await setupBoth();
    const final = { ...fallback, output_tokens_details: { thinking_tokens: 3 } };
    for await (const _ of await open(clientFor(whole(final))));
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(counts(span)).toEqual({ input: 5 + 2 + 11, output: 7 });
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBe(3);
  });

  it("leaving the loop early is not an error and keeps the counts so far", async () => {
    const { spanExporter } = await setupBoth();
    for await (const event of await open(clientFor(opening, { hold: true }))) {
      if (event.type === "content_block_delta") break;
    }
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    expect(getAttr(spans[0], "error.type")).toBeUndefined();
    expect(counts(spans[0])).toEqual({ input: 11, output: 1 });
  });

  it.each(["message_delta", "message_stop"])("leaving the loop at %s keeps the full counts", async (last) => {
    const { spanExporter } = await setupBoth();
    for await (const event of await open(clientFor(whole({ output_tokens: 7 }), { hold: true }))) {
      if (event.type === last) break;
    }
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(span.status.code).toBe(SpanStatusCode.OK);
    expect(counts(span)).toEqual({ input: 11, output: 7 });
    expect(getAttr(span, "gen_ai.response.finish_reasons")).toEqual(["end_turn"]);
  });

  it("cancelling is an error and keeps the counts so far", async () => {
    const { spanExporter } = await setupBoth();
    const stream = await open(clientFor(opening, { hold: true }));
    const read = (async () => {
      for await (const event of stream) {
        if (event.type === "content_block_delta") setTimeout(() => stream.controller.abort(), 5);
      }
    })();
    await read.catch(() => undefined);
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    expect(counts(spans[0])).toEqual({ input: 11, output: 1 });
  });

  it("cancelling and then leaving the loop is still an error", async () => {
    const { spanExporter } = await setupBoth();
    const stream = await open(clientFor(opening, { hold: true }));
    for await (const event of stream) {
      if (event.type !== "content_block_delta") continue;
      stream.controller.abort();
      break;
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    expect(counts(spans[0])).toEqual({ input: 11, output: 1 });
  });

  it("a failure partway through records the error the app gets", async () => {
    const { spanExporter } = await setupBoth();
    const overloaded = { type: "error", error: { type: "overloaded_error", message: "Overloaded" } };
    let caught: unknown;
    try {
      for await (const _ of await open(clientFor([...opening, overloaded])));
    } catch (err) {
      caught = err;
    }
    expect(caught).toBeInstanceOf(Error);
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    expect(getAttr(spans[0], "error.type")).toBe((caught as Error).constructor.name);
    expect(counts(spans[0])).toEqual({ input: 11, output: 1 });
  });
});

describe("Anthropic token counts — a model that declines partway through a stream", () => {
  it.each(Object.entries(streams))("%s names the model that answered and counts both", async (_form, open) => {
    const { spanExporter } = await setupBoth();
    const takeover = { type: "fallback", from: { model: "claude-x" }, to: { model: "claude-fallback" } };
    const events = [
      ...opening,
      { type: "content_block_stop", index: 0 },
      { type: "content_block_start", index: 1, content_block: takeover },
      { type: "content_block_stop", index: 1 },
      { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: fallback },
      { type: "message_stop" },
    ];
    for await (const _ of await open(clientFor(events)));
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(getAttr(span, "gen_ai.response.model")).toBe("claude-fallback");
    expect(counts(span)).toEqual({ input: 5 + 2 + 11, output: 7 });
  });
});

describe("Anthropic token counts — message threads and tool runners", () => {
  const { OK, ERROR } = SpanStatusCode;
  const first = { input_tokens: 11, output_tokens: 7 };
  const second = { input_tokens: 30, output_tokens: 5 };
  const stopped = (delta: object, content_block: object): Event[] => [
    opening[0]!,
    { type: "content_block_start", index: 0, content_block },
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta, usage: first },
    { type: "message_stop" },
  ];
  const weather = { name: "weather", input_schema: { type: "object" }, run: () => "sunny", parse: (input: unknown) => input };
  const lost = { error: { details: { error_code: "thread_not_found" } } };
  const resumption = { type: "available", token: "synthetic" };

  it.each<[string, (() => Response | Promise<Response>)[], (messages: any) => Promise<unknown>, unknown[]]>([
    ["it runs a tool in between", [
      answering(stopped({ stop_reason: "tool_use" }, { type: "tool_use", id: "toolu_1", name: "weather", input: {} })).fetch,
      answering(whole(second)).fetch,
    ], async (messages) => {
      for await (const _ of messages.toolRunner({ ...params, tools: [weather], stream: true }));
    }, [[OK, first], [OK, second]]],
    ["Anthropic has lost the thread", [
      answering(whole(first)).fetch,
      () => Response.json(lost, { status: 404 }),
      answering(whole(second)).fetch,
    ], async (messages) => {
      const thread = messages.thread({ model: params.model, max_tokens: 64 });
      for (const _ of ["one", "two"]) await thread.stream(params.messages).finalMessage();
    }, [[OK, first], [ERROR, {}], [OK, second]]],
    ["it resumes an answer that was cut off", [
      answering(stopped({ stop_reason: "max_tokens", stop_details: { resumption } }, { type: "text", text: "Hel" })).fetch,
      answering(whole(second)).fetch,
    ], (messages) => messages.thread({ model: params.model, max_tokens: 64 }).stream(params.messages).finalMessage(),
    [[OK, first], [OK, second]]],
  ])("records each request with its own counts when %s", async (_why, answers, app, recorded) => {
    const { spanExporter } = await setupBoth();
    const middleware = [newest.betaAutoResumeMiddleware({ maxResumes: 1 })];
    await app(beta({ fetch: async () => answers.shift()!() }, { middleware }));
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(answers).toEqual([]);
    expect(spans.map((span) => [span.status.code, counts(span)])).toEqual(
      recorded.map(([status, usage]: any) => [status, { input: usage.input_tokens, output: usage.output_tokens }])
    );
  });

  const { Stream } = load("anthropic-v1/streaming");
  const open = () => streams["thread().stream()"]!(clientFor(whole(first)));

  it("leaving a thread ends only its own request when another stream shares the signal", async () => {
    const { spanExporter } = await setupBoth();
    const messages = beta(clientFor(opening, { hold: true }));
    const stream = messages.thread({ model: params.model, max_tokens: 64 }).stream(params.messages);
    const done = stream.done().catch(() => undefined);
    let sibling;
    for await (const event of stream) {
      if (event.type !== "content_block_delta") continue;
      sibling = await messages.create({ ...params, model: "claude-y", stream: true }, { signal: stream.controller.signal });
      break;
    }
    await done;
    expect(sibling.controller.signal.aborted).toBe(true);
    expect(findSpans(spanExporter, "chat claude-x").map((span) => [span.status.code, counts(span)])).toEqual([
      [OK, { input: 11, output: 1 }],
    ]);
    expect(findSpans(spanExporter, "chat claude-y").map((span) => span.status.code)).toEqual([ERROR]);
  });

  it("reports a failure making the helper's stream and passes the original error through", async () => {
    const { spanExporter } = await setupBoth();
    const failure = new newest.AnthropicError("cannot construct stream");
    const make = Stream.fromSSEResponse;
    const factory = vi.spyOn(Stream, "fromSSEResponse")
      .mockImplementationOnce((...args) => Reflect.apply(make, Stream, args))
      .mockImplementationOnce(() => { throw failure; });
    try {
      await expect(open().finalMessage()).rejects.toBe(failure);
      expect(factory).toHaveBeenCalledTimes(2);
    } finally {
      factory.mockRestore();
    }
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans.map((span) => [span.status.code, getAttr(span, "error.type")])).toEqual([[ERROR, "AnthropicError"]]);
  });

  it("leaves the counts out if Struct can't follow the stream, which the app still gets", async () => {
    const { spanExporter } = await setupBoth();
    const changed = vi.spyOn(Stream, "fromSSEResponse").mockImplementationOnce(() => {
      throw new Error("the package has changed");
    });
    const { content } = await open().finalMessage();
    changed.mockRestore();
    expect(content).toEqual([{ type: "text", text: "Hello there" }]);
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans.map((span) => [span.status.code, counts(span)])).toEqual([[OK, { input: undefined, output: undefined }]]);
  });

  it("frees a finished call while the app keeps the stream", async () => {
    await setupBoth();
    const kept: unknown[] = [];
    const callIn = async (read: (stream: any) => Promise<unknown>) => {
      const pendingToolCalls = {};
      const stream = runWithContext({ pendingToolCalls }, open);
      kept.push(stream);
      await read(stream);
      return new WeakRef(pendingToolCalls);
    };
    const contexts = [];
    for (let call = 0; call < 20; call++) {
      contexts.push(await callIn((stream) => stream.finalMessage()));
      contexts.push(await callIn(async (stream) => { for await (const _ of stream) break; }));
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
    setFlagsFromString("--expose-gc");
    const collect = runInNewContext("gc");
    // The first collection may only finish one that was under way, and keep what was in use when that began.
    await vi.waitFor(() => {
      collect();
      expect(contexts.filter((context) => context.deref()).length).toBeLessThan(5);
    });
    expect(kept).toHaveLength(40);
  });

  it("frees cancelled and failed calls while the app keeps the streams and runners", async () => {
    await setupBoth();
    const kept: unknown[] = [];
    const contexts: WeakRef<object>[] = [];
    const openTelemetry = { tracerProvider: new BasicTracerProvider() };
    const overloaded = { type: "error", error: { type: "overloaded_error", message: "Overloaded" } };
    async function call(mode: string, cancel: boolean) {
      const messages = beta(cancel ? clientFor(opening, { hold: true }) : clientFor([...opening, overloaded]), { openTelemetry });
      const pendingToolCalls = {};
      contexts.push(new WeakRef(pendingToolCalls));
      const runner = mode === "thread" ? undefined : messages.toolRunner({
        ...params, stream: true, tools: [], runToolsEagerly: mode === "eager",
      });
      const stream = await runWithContext({ pendingToolCalls }, () => runner
        ? firstOf(runner)
        : messages.thread({ model: params.model, max_tokens: 64 }).stream(params.messages));
      kept.push(stream);
      if (runner) kept.push(runner);
      if (cancel) stream.on("text", () => stream.controller.abort());
      await expect(stream.done()).rejects.toBeInstanceOf(cancel ? newest.APIUserAbortError : newest.APIError);
    }
    for (const mode of ["thread", "runner", "eager"]) {
      for (let i = 0; i < 5; i++) {
        await call(mode, true);
        await call(mode, false);
      }
    }
    setFlagsFromString("--expose-gc");
    const collect = runInNewContext("gc");
    await vi.waitFor(() => {
      collect();
      expect(contexts.filter((context) => context.deref()).length).toBeLessThan(5);
    });
    expect(kept).toHaveLength(50);
  });

  it("unpatch() puts the package's own methods back", async () => {
    const messages = newest.Anthropic.Beta.Messages.prototype;
    const thread = Object.getPrototypeOf(beta({}).thread({ model: "claude-x", max_tokens: 64 }));
    const methods = () => [messages.create, messages.stream, messages.thread, messages._toolRunnerThread, thread._stream, Stream.fromSSEResponse];
    await unpatch();
    const own = methods();
    patchCopy((await setupBoth()).sdk, newest);
    await open().finalMessage();
    expect(methods().filter((method, n) => method === own[n])).toEqual([]);
    await unpatch();
    expect(methods()).toEqual(own);
    patchCopy((await setupBoth()).sdk, newest);
  });
});

describe("Anthropic token counts — through LangChain", () => {
  const calls = {
    "invoke()": (model: ChatAnthropic) => model.invoke("hi"),
    "stream()": async (model: ChatAnthropic) => {
      for await (const _ of await model.stream("hi"));
    },
  };

  it.each(Object.entries(calls))("%s adds up every attempt and records thinking tokens", async (form, call) => {
    const { spanExporter } = await setupBoth();
    const usage = { ...fallback, output_tokens_details: { thinking_tokens: 3 } };
    const clientOptions = answering(form === "stream()" ? whole(usage) : usage);
    await call(new ChatAnthropic({ model: "claude-x", apiKey: "test-key", maxRetries: 0, clientOptions }));
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans).toHaveLength(1);
    expect(counts(spans[0])).toEqual({ input: 5 + 2 + 11, output: 7 });
    expect(getAttr(spans[0], "gen_ai.usage.cache_read.input_tokens")).toBe(2);
    expect(getAttr(spans[0], "gen_ai.usage.reasoning.output_tokens")).toBe(3);
  });

  it.each(Object.entries(calls))("%s records thinking tokens for a single attempt", async (form, call) => {
    const { spanExporter } = await setupBoth();
    const usage = { input_tokens: 11, output_tokens: 7, output_tokens_details: { thinking_tokens: 3 } };
    const clientOptions = answering(form === "stream()" ? whole(usage) : usage);
    await call(new ChatAnthropic({ model: "claude-x", apiKey: "test-key", maxRetries: 0, clientOptions }));
    const [span] = findSpans(spanExporter, "chat claude-x");
    expect(counts(span)).toEqual({ input: 11, output: 7 });
    expect(getAttr(span, "gen_ai.usage.reasoning.output_tokens")).toBe(3);
  });

  it.each([
    ["thinking", { input_tokens: 11, output_tokens: 7, output_tokens_details: { thinking_tokens: 3 } }],
    ["two attempts", fallback],
  ])("records no tokens for an answer with %s that LangChain had stored", async (_kind, usage) => {
    const { spanExporter } = await setupBoth();
    const cache = new InMemoryCache();
    const model = new ChatAnthropic({ model: "claude-x", apiKey: "test-key", maxRetries: 0, clientOptions: answering(usage), cache });
    await model.invoke("hi");
    await model.invoke("hi");
    const [, again] = findSpans(spanExporter, "chat claude-x");
    expect(counts(again)).toEqual({ input: 0, output: 0 });
    expect(getAttr(again, "gen_ai.usage.cache_read.input_tokens")).toBeUndefined();
    expect(getAttr(again, "gen_ai.usage.reasoning.output_tokens")).toBeUndefined();
  });
});
