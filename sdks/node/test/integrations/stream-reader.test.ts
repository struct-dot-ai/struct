/**
 * An app reads a model's answer through the reader its AI package made. With Struct on, it gets a
 * stand-in that inherits from that reader. The first cases run on the oldest and newest supported
 * release of each package, without Struct and then with it.
 */
import { createServer, type Server } from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import { setTimeout as wait } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { SpanStatusCode } from "@opentelemetry/api";
import { BasicTracerProvider, type ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { getSessionId, isGenAiSuppressed, runWithContext } from "../../src/context.js";
import type { StructSDK } from "../../src/core.js";
import { patchCopy, wrapCreate } from "../../src/integrations/anthropic.js";
import * as langchain from "../../src/integrations/langchain.js";
import { setupBoth } from "../helpers/e2e-setup.js";

type Stream = AsyncIterable<any>;
type Reader = AsyncIterableIterator<any>;

const load = createRequire(import.meta.url);

const events = [
  { type: "message_start", message: { id: "msg_1", model: "claude-x", content: [], usage: { input_tokens: 7 } } },
  { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
  { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hello" } },
  { type: "content_block_stop", index: 0 },
  { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 3 } },
  { type: "message_stop" },
];

let server: Server;
let baseURL: string;

beforeAll(async () => {
  server = createServer((request, response) => {
    request.resume();
    response.writeHead(200, { "content-type": "text/event-stream" });
    response.end(events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(""));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  baseURL = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterAll(() => new Promise((resolve) => server.close(resolve)));

interface Streaming {
  call: string;
  instrument(sdk: StructSDK): void;
  open(): Promise<Stream>;
  /** Whether an `await using` block can dispose of the package's reader. */
  disposable: boolean;
}

/** Whether it can dispose of a generator: Node 24 and later. */
const generatorsAreDisposable = (Symbol as any).asyncDispose in (async function* () {})();

function anthropicCalls(release: string, library: string, options?: object): Streaming[] {
  const mod = load(library);
  const params = { model: "claude-x", max_tokens: 16, messages: [{ role: "user", content: "hi" }], stream: true };
  const client = () => new mod.Anthropic({ apiKey: "offline-test-key", baseURL, maxRetries: 0, ...options });
  const instrument = (sdk: StructSDK) => void patchCopy(sdk, mod);
  const row = { instrument, disposable: generatorsAreDisposable && !options };
  return [
    { ...row, call: `${release} messages.create()`, open: () => client().messages.create(params) },
    { ...row, call: `${release} beta.messages.create()`, open: () => client().beta.messages.create(params) },
  ];
}

function langchainModel(library: string): any {
  return new (load(`${library}/utils/testing`).FakeListChatModel)({ responses: ["Hello"] });
}

function instrumentLangchain(sdk: StructSDK, library: string): void {
  langchain.patchCallbacksCopy(sdk, load(`${library}/callbacks/manager`));
  langchain.patchChatModelsCopy(sdk, load(`${library}/language_models/chat_models`));
  langchain.patchStreamCopy(sdk, load(`${library}/utils/stream`));
  langchain.patchRunnablesCopy(sdk, load(`${library}/runnables`));
}

function langchainCalls(release: string, library: string): Streaming[] {
  const instrument = (sdk: StructSDK) => instrumentLangchain(sdk, library);
  const open = () => langchainModel(library).stream("hi");
  return [{ call: `${release} model.stream()`, instrument, open, disposable: generatorsAreDisposable }];
}

const contentOf = (piece: any): unknown => piece.content ?? piece;

/** The name of everything the app can reach on `reader`, inherited or not. */
function offers(reader: object): string[] {
  const names = new Set<string>();
  for (let level = reader; level && level !== Object.prototype; level = Object.getPrototypeOf(level)) {
    for (const key of Reflect.ownKeys(level)) names.add(String(key));
  }
  return [...names].sort();
}

describe.each([
  ...anthropicCalls("@anthropic-ai/sdk 0.30", "@anthropic-ai/sdk"),
  ...anthropicCalls("@anthropic-ai/sdk 1.25", "anthropic-v1"),
  ...anthropicCalls("@anthropic-ai/sdk 1.25, with its own tracing on,", "anthropic-v1", {
    openTelemetry: { tracerProvider: new BasicTracerProvider() },
  }),
  ...langchainCalls("@langchain/core 0.3", "langchain-core-v0"),
  ...langchainCalls("@langchain/core 1.5", "@langchain/core"),
])("$call", ({ instrument, open, disposable }) => {
  /** `app` gets the same with Struct as without it, and Struct records its one call. */
  async function expectSame(app: (reader: Reader, stream: Stream) => Promise<unknown>): Promise<ReadableSpan> {
    const run = async () => {
      const stream = await open();
      return app(stream[Symbol.asyncIterator]() as Reader, stream);
    };
    const withoutStruct = await run();
    const { sdk, spanExporter } = await setupBoth();
    instrument(sdk);
    expect(await run()).toEqual(withoutStruct);
    expect(spanExporter.getFinishedSpans()).toHaveLength(1);
    return spanExporter.getFinishedSpans()[0]!;
  }

  it("reads one piece by hand and loops over the rest", async () => {
    const span = await expectSame(async (reader) => {
      const pieces = [contentOf((await reader.next()).value)];
      for await (const piece of reader) pieces.push(contentOf(piece));
      return pieces;
    });
    expect(span.status.code).toBe(SpanStatusCode.OK);
  });

  it("reads one piece by hand and leaves the loop early", async () => {
    const span = await expectSame(async (reader) => {
      const pieces = [contentOf((await reader.next()).value)];
      for await (const piece of reader) {
        pieces.push(contentOf(piece));
        break;
      }
      return { pieces, readOn: await reader.next().catch(String) };
    });
    expect(span.status.code).not.toBe(SpanStatusCode.ERROR);
  });

  it.runIf(disposable)("reads one piece by hand and disposes of the reader", async () => {
    await expectSame(async (reader) => {
      const first = contentOf((await reader.next()).value);
      await (reader as any)[Symbol.asyncDispose]();
      return { first, readOn: await reader.next().catch(String) };
    });
  });

  it("finds everything the package's reader offers", async () => {
    const span = await expectSame(async (reader, stream) => {
      const found = offers(reader);
      // Another tracer may put its own methods over the reader's.
      reader.next = reader.next.bind(reader);
      while (!(await reader.next()).done);
      // LangChain's stream is its own reader. A stand-in for it couldn't run its native methods.
      return { found, isTheStream: reader === stream };
    });
    expect(span.status.code).toBe(SpanStatusCode.OK);
  });
});

it.each(["langchain-core-v0", "@langchain/core"])("a model's generator in %s offers what it does without Struct, and reads in its call's context", async (library) => {
  const model = langchainModel(library);
  const chunks = model._streamResponseChunks.bind(model);
  const contexts: unknown[] = [];
  model._streamResponseChunks = (...args: unknown[]) => (contexts.push(getSessionId(), isGenAiSuppressed()), chunks(...args));
  const withoutStruct = offers(model._streamIterator("hi"));
  instrumentLangchain((await setupBoth()).sdk, library);
  const generator = runWithContext({ sessionId: "the call" }, () => model._streamIterator("hi"));
  expect(offers(generator)).toEqual(withoutStruct);
  expect((await read(generator)).map(contentOf).join("")).toBe("Hello");
  expect(contexts).toEqual(["the call", true]);
});

const lost = new Error("connection lost");

interface Behavior {
  /** The second read fails. */
  fails?: boolean;
  /** Its methods answer at once, not with a promise. */
  atOnce?: boolean;
  onRead?: () => void;
}

/** Reads `events`, and starts again once a call is done with it, so that the next one can use it. */
function newReader({ fails, atOnce, onRead }: Behavior = {}): Reader {
  let at = 0;
  const end = (value?: unknown) => ((at = 0), { done: true, value });
  const read = () => {
    onRead?.();
    if (at === events.length) return end();
    if (!fails || at === 0) return { done: false, value: events[at++] };
    end();
    throw lost;
  };
  const answer = (step: () => unknown): any => (atOnce ? step() : (async () => step())());
  return {
    next: () => answer(read),
    return: (value) => answer(() => end(value)),
    [Symbol.asyncIterator]() {
      return this;
    },
  };
}

const streamOver = (reader: Reader): Stream => ({ [Symbol.asyncIterator]: () => reader });

/** Every call gets a new stream that hands out the same reader. */
function oneReader(behavior?: Behavior): () => Stream {
  const reader = newReader(behavior);
  return () => streamOver(reader);
}

/** Every call gets the same stream, which opens a new reader each time. */
function oneStream(behavior?: Behavior): () => Stream {
  const stream = { controller: new AbortController(), [Symbol.asyncIterator]: () => newReader(behavior) };
  return () => stream;
}

const promised = <T>(answer: () => T) => async () => answer();

type Create = () => Promise<Stream>;

/** Another copy of Struct, as when one part of an app imports it and another requires it. */
let otherCopy: typeof import("../../src/integrations/anthropic.js");

beforeAll(async () => {
  vi.resetModules();
  otherCopy = await import("../../src/integrations/anthropic.js");
  expect(otherCopy.wrapCreate).not.toBe(wrapCreate);
});

/**
 * Struct's `messages.create()` over a package whose own one returns `answer()`. The calls go
 * through each of the copies of Struct in `wraps` in turn.
 */
function createFrom(answer: () => unknown, wraps = [wrapCreate]): Create {
  const creates = wraps.map((wrap) => wrap(answer as never) as (params: object) => ReturnType<Create>);
  let calls = 0;
  return () => creates[calls++ % creates.length]!({ model: "claude-x", stream: true });
}

const endings: { how: string; leaveAfter?: number; fails?: boolean }[] = [
  { how: "reads to the end" },
  { how: "leaves early", leaveAfter: 1 },
  { how: "gets an error from a read", fails: true },
];

/** What an app gets from `stream`: its events, up to `leaveAfter` of them, and any error. */
async function read(stream: Stream, leaveAfter?: number): Promise<unknown[]> {
  const got: unknown[] = [];
  try {
    for await (const event of stream) if (got.push(event) === leaveAfter) break;
  } catch (error) {
    got.push(error);
  }
  return got;
}

describe.each<[string, (behavior: Behavior) => unknown, { recorded: number }]>([
  ["without a promise, and next() answers at once", (behavior) => streamOver(newReader({ ...behavior, atOnce: true })), { recorded: 0 }],
  ["in a promise, and next() answers at once", async (behavior) => streamOver(newReader({ ...behavior, atOnce: true })), { recorded: 1 }],
  [
    "in a promise, and looking up throw() on its reader fails",
    async (behavior) => {
      const unreadable = { get() { throw new Error("not readable"); } };
      return streamOver(Object.defineProperty(newReader(behavior), "throw", unreadable));
    },
    { recorded: 1 },
  ],
])("create() returns a stream %s", (_kind, answer, { recorded }) => {
  it.each(endings)("the app $how as it does without Struct", async ({ leaveAfter, fails }) => {
    const create = createFrom(() => answer({ fails }));
    const withoutStruct = await read(await create(), leaveAfter);
    const { spanExporter } = await setupBoth();
    expect(await read(await create(), leaveAfter)).toEqual(withoutStruct);
    expect(spanExporter.getFinishedSpans()).toHaveLength(recorded);
  });
});

describe.each<[string, typeof promised]>([
  ["without a promise", (answer) => answer as never],
  ["in a promise", promised],
])("the reader of a stream %s", (_how, wrap) => {
  it("gets what the app sends, in the call's context, and the app gets its answers", async () => {
    await setupBoth();
    const received: unknown[] = [];
    const answers = { next: { done: false, value: events[0] }, return: { done: true }, throw: { done: true } };
    const names = ["next", "return", "throw"] as const;
    const method = (name: keyof typeof answers) => (...args: unknown[]) => (received.push([name, getSessionId(), ...args]), answers[name]);
    const startsAgain = newReader();
    const reader: any = { [Symbol.asyncIterator]: () => startsAgain };
    for (const name of names) reader[name] = method(name);
    const create = createFrom(wrap(() => streamOver(reader)));
    // An app may copy the methods to a reader of its own.
    const opened: any = { ...(await runWithContext({ sessionId: "the call" }, create))[Symbol.asyncIterator]() };
    for (const name of names) expect(await opened[name]("sent")).toBe(answers[name]);
    expect(received).toEqual(names.map((name) => [name, "the call", "sent"]));
    expect(opened[Symbol.asyncIterator]()).toBe(startsAgain);
  });

  it("may have only next(), and answer at once", async () => {
    await setupBoth();
    const answer = { done: false, value: events[0] };
    const create = createFrom(wrap(() => streamOver({ next: () => answer } as never)));
    const opened: any = (await create())[Symbol.asyncIterator]();
    expect(opened.next()).toBe(answer);
    expect(Symbol.asyncIterator in opened).toBe(false);
    expect(await opened.return("sent")).toEqual({ done: true, value: "sent" });
    await expect(opened.throw(lost)).rejects.toBe(lost);
  });
});

describe("two calls in a row are each recorded once, with their answer", () => {
  /** After each `create()`, the app reads one piece by hand and loops over the rest. */
  async function expectBothRecorded(create: Create): Promise<void> {
    const { spanExporter } = await setupBoth();
    for (let call = 0; call < 2; call++) {
      const reader = (await create())[Symbol.asyncIterator]() as Reader;
      expect([(await reader.next()).value, ...(await read(reader))]).toEqual(events);
    }
    const answer = { "gen_ai.response.id": "msg_1", "gen_ai.usage.input_tokens": 7, "gen_ai.usage.output_tokens": 3 };
    expect(spanExporter.getFinishedSpans().map((span) => span.attributes)).toMatchObject([answer, answer]);
  }

  it.each<[string, (reader: Reader) => Reader]>([
    ["an ordinary one", (reader) => reader],
    ["a frozen one", (reader) => Object.freeze(reader)],
  ])("when they get the same reader, %s, which stays as it is", async (_kind, prepare) => {
    const reader = prepare(newReader());
    const own = { ...reader };
    await expectBothRecorded(createFrom(async () => streamOver(reader)));
    expect({ ...reader }).toEqual(own);
  });

  it("when they get the same stream", async () => {
    await expectBothRecorded(createFrom(promised(oneStream())));
  });

  it("when they get the same stream, and another tracer follows it in each call too", async () => {
    const stream = oneStream()();
    const ended: number[] = [];
    let calls = 0;
    const create = createFrom(async () => {
      const call = ++calls;
      const open = stream[Symbol.asyncIterator];
      // Like dd-trace, it copies what is on the function it wraps, and wraps next() on the reader it gets.
      stream[Symbol.asyncIterator] = Object.assign(() => {
        const reader = open.call(stream);
        const next = reader.next;
        reader.next = async () => {
          const result = await next.call(reader);
          if (result.done) ended.push(call);
          return result;
        };
        return reader;
      }, open);
      return stream;
    });
    await expectBothRecorded(create);
    expect(ended).toEqual([1, 1, 2]);
  });
});

const sameStream = (first: Stream) => first;
const handsOnItsReader = (first: Stream) => ({ [Symbol.asyncIterator]: () => first[Symbol.asyncIterator]() });

it.each<[string, typeof sameStream, string, () => typeof wrapCreate]>([
  ["the same stream", sameStream, "second call", () => wrapCreate],
  ["the same stream, through another copy of Struct", sameStream, "second call", () => otherCopy.wrapCreate],
  ["a stream that hands on its reader", handsOnItsReader, "first call", () => wrapCreate],
  ["a stream that hands on its reader, through another copy of Struct", handsOnItsReader, "first call", () => otherCopy.wrapCreate],
])("a call the app hasn't read yet and a second one that gets %s are both recorded", async (_second, from, readsIn, copy) => {
  const { spanExporter } = await setupBoth();
  const contexts: unknown[] = [];
  const stream = oneStream({ onRead: () => contexts.push(getSessionId()) })();
  const first = await runWithContext({ sessionId: "first call" }, createFrom(async () => stream, [copy()]));
  const second = await runWithContext({ sessionId: "second call" }, createFrom(async () => from(first)));
  expect(await read(second)).toEqual(events);
  expect(await read(first)).toEqual(events);
  const recorded = spanExporter.getFinishedSpans().map((span) => span.attributes["gen_ai.conversation.id"]);
  expect(recorded.sort()).toEqual(["first call", "second call"]);
  expect(contexts[0]).toBe(readsIn);
});

const bothCopies = () => [wrapCreate, otherCopy.wrapCreate];

describe.each<[string, typeof oneStream, () => (typeof wrapCreate)[]]>([
  ["the same reader", oneReader, () => [wrapCreate]],
  ["the same reader, through two copies of Struct in turn", oneReader, bothCopies],
  ["the same stream", oneStream, () => [wrapCreate]],
  ["the same stream, through two copies of Struct in turn", oneStream, bothCopies],
])("many calls, one after the other, that get %s", (_shared, from, copies) => {
  const sessions = Array.from({ length: 50 }, (_, call) => `session ${call}`);

  it.each(endings)("the app $how: each read has one layer and its own call's context, and finished calls are freed", async ({ leaveAfter, fails }) => {
    const { spanExporter } = await setupBoth();
    Error.stackTraceLimit = Infinity;
    const reads: Array<{ session?: string; depth: number }> = [];
    const onRead = () => reads.push({ session: getSessionId(), depth: new Error().stack!.split("\n").length });
    const create = createFrom(promised(from({ fails, onRead })), copies());

    const call = async (sessionId: string): Promise<WeakRef<object>> => {
      // Part of the call's context, so it stays in memory for as long as Struct keeps that.
      const pendingToolCalls = {};
      const stream = await runWithContext({ sessionId, pendingToolCalls }, create);
      expect(await read(stream, leaveAfter)).toEqual(fails ? [events[0], lost] : events.slice(0, leaveAfter));
      return new WeakRef(pendingToolCalls);
    };
    const contexts: Array<WeakRef<object>> = [];
    const depths = new Set<number>();
    for (const session of sessions) {
      reads.length = 0;
      contexts.push(await call(session));
      expect(new Set(reads.map((read) => read.session))).toEqual(new Set([session]));
      depths.add(Math.max(...reads.map((read) => read.depth)));
    }
    expect(depths.size).toBe(1);
    const spans = spanExporter.getFinishedSpans().map((span) => span.attributes);
    expect(spans.map((span) => span["gen_ai.conversation.id"])).toEqual(sessions);
    if (!fails) expect(spans.map((span) => span["gen_ai.response.id"])).toEqual(spans.map(() => "msg_1"));

    await wait(20);
    setFlagsFromString("--expose-gc");
    runInNewContext("gc")();
    // The stream keeps the last call, and a span export keeps the call that started it.
    expect(contexts.filter((context) => context.deref()).length).toBeLessThan(5);
  });
});

it.each<[string, (reader: Reader) => Stream]>([
  ["is its own reader", (reader) => reader],
  ["has a separate reader", streamOver],
  ["is a reader, and has a separate one", (reader) => ({ next: newReader().next, ...streamOver(reader) })],
])("a LangChain stream that %s is read in its call's context", async (_kind, streamFrom) => {
  const { sdk } = await setupBoth();
  const contexts: unknown[] = [];
  const reader = newReader({ onRead: () => contexts.push([getSessionId(), isGenAiSuppressed()]) });
  class BaseChatModel {
    async stream() {
      return streamFrom(reader);
    }
  }
  langchain.patchChatModelsCopy(sdk, { BaseChatModel });
  const stream = await runWithContext({ sessionId: "the call" }, () => new BaseChatModel().stream());
  const opened = stream[Symbol.asyncIterator]() as Reader;
  expect([(await opened.next()).value, ...(await read(opened))]).toEqual(events);
  expect(await opened.return!("sent")).toEqual({ done: true, value: "sent" });
  expect(new Set(contexts.map(String))).toEqual(new Set(["the call,true"]));
});
