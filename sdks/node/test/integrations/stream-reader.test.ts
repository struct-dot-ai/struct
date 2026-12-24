/**
 * An app reads a model's answer through the reader its AI package made. With Struct on, the app
 * keeps that reader, so everything it offers works as it does without Struct. Each case runs on the
 * oldest and newest supported release of the package, first without Struct and then with it.
 */
import { createServer, type Server } from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import { setTimeout as wait } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { SpanStatusCode } from "@opentelemetry/api";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { getSessionId, runWithContext } from "../../src/context.js";
import type { StructSDK } from "../../src/core.js";
import { getIntegrationsState } from "../../src/global-state.js";
import { patchCopy, wrapCreate } from "../../src/integrations/anthropic.js";
import * as langchain from "../../src/integrations/langchain.js";
import { setupBoth } from "../helpers/e2e-setup.js";

type Reader = AsyncIterableIterator<any>;

interface Streaming {
  call: string;
  instrument(sdk: StructSDK): void;
  open(): Promise<Reader>;
}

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

function anthropicCalls(release: string, library: string): Streaming[] {
  const mod = load(library);
  const params = { model: "claude-x", max_tokens: 16, messages: [{ role: "user", content: "hi" }], stream: true };
  const client = () => new mod.Anthropic({ apiKey: "offline-test-key", baseURL, maxRetries: 0 });
  const instrument = (sdk: StructSDK) => void patchCopy(sdk, mod);
  const readerOf = async (stream: Promise<any>): Promise<Reader> => (await stream)[Symbol.asyncIterator]();
  return [
    { call: `${release} messages.create()`, instrument, open: () => readerOf(client().messages.create(params)) },
    { call: `${release} beta.messages.create()`, instrument, open: () => readerOf(client().beta.messages.create(params)) },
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
  const open = async () => (await langchainModel(library).stream("hi"))[Symbol.asyncIterator]();
  return [{ call: `${release} model.stream()`, instrument: (sdk) => instrumentLangchain(sdk, library), open }];
}

const contentOf = (piece: any): unknown => piece.content ?? piece;

/** Whether leaving an `await using` block can dispose of a generator: Node 24 and later. */
const disposable = (Symbol as any).asyncDispose in (async function* () {})();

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
  ...langchainCalls("@langchain/core 0.3", "langchain-core-v0"),
  ...langchainCalls("@langchain/core 1.5", "@langchain/core"),
])("$call", ({ instrument, open }) => {
  /** `app` gets the same with Struct as without it, and Struct records its one call. */
  async function expectSame(app: (reader: Reader) => Promise<unknown>): Promise<ReadableSpan> {
    const withoutStruct = await app(await open());
    const { sdk, spanExporter } = await setupBoth();
    instrument(sdk);
    expect(await app(await open())).toEqual(withoutStruct);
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
    await expectSame(async (reader) => {
      const pieces = [contentOf((await reader.next()).value)];
      for await (const piece of reader) {
        pieces.push(contentOf(piece));
        break;
      }
      return { pieces, readOn: await reader.next().catch(String) };
    });
  });

  it.runIf(disposable)("reads one piece by hand and disposes of the reader", async () => {
    await expectSame(async (reader) => {
      const first = contentOf((await reader.next()).value);
      await (reader as any)[Symbol.asyncDispose]();
      return { first, readOn: await reader.next().catch(String) };
    });
  });

  it("finds everything the package's reader offers", async () => {
    const span = await expectSame(async (reader) => {
      const found = offers(reader);
      while (!(await reader.next()).done);
      return found;
    });
    expect(span.status.code).toBe(SpanStatusCode.OK);
  });
});

it.each(["langchain-core-v0", "@langchain/core"])("a model in %s keeps LangChain's own generator", async (library) => {
  const withoutStruct = offers(langchainModel(library)._streamIterator("hi"));
  instrumentLangchain((await setupBoth()).sdk, library);
  expect(offers(langchainModel(library)._streamIterator("hi"))).toEqual(withoutStruct);
});

it.each<[string, PropertyDescriptor]>([
  ["holds something else", { value: {}, writable: true }],
  ["can't be read", { get() { throw new Error("not readable"); } }],
  ["can't be set", { value: undefined, writable: false }],
])("the app still reads its stream when the place where Struct keeps track of streams %s", async (_problem, place) => {
  instrumentLangchain((await setupBoth()).sdk, "@langchain/core");
  const state = getIntegrationsState();
  Object.defineProperty(state, "followedStreams", { ...place, configurable: true });
  try {
    const pieces = [];
    for await (const piece of await langchainModel("@langchain/core").stream("hi")) pieces.push(contentOf(piece));
    expect(pieces.join("")).toBe("Hello");
  } finally {
    delete state.followedStreams;
  }
});

/** Reads `events`, and starts again after the last one, so a second call can use it too. */
function reusableReader(): Reader {
  let at = 0;
  const end = (value?: unknown) => ((at = 0), { done: true as const, value });
  return {
    next: async () => (at < events.length ? { done: false, value: events[at++] } : end()),
    return: async (value) => end(value),
    [Symbol.asyncIterator]() {
      return this;
    },
  };
}

type Create = () => Promise<AsyncIterable<any>>;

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

describe("two calls in a row are each recorded once, with their answer", () => {
  /** After each `create()`, the app reads one piece by hand and loops over the rest. */
  async function expectBothRecorded(create: Create): Promise<void> {
    const { spanExporter } = await setupBoth();
    for (let call = 0; call < 2; call++) {
      const reader = (await create())[Symbol.asyncIterator]() as Reader;
      const pieces = [(await reader.next()).value];
      for await (const piece of reader) pieces.push(piece);
      expect(pieces).toEqual(events);
    }
    const answer = { "gen_ai.response.id": "msg_1", "gen_ai.usage.input_tokens": 7, "gen_ai.usage.output_tokens": 3 };
    expect(spanExporter.getFinishedSpans().map((span) => span.attributes)).toMatchObject([answer, answer]);
  }

  it.each<[string, (reader: Reader) => Reader, { changed: boolean }]>([
    ["an ordinary one", (reader) => reader, { changed: true }],
    ["a frozen one", (reader) => Object.freeze(reader), { changed: false }],
    [
      "one whose return() is fixed",
      (reader) => Object.defineProperty(reader, "return", { writable: false, configurable: false }),
      { changed: false },
    ],
  ])("when they get the same reader, %s", async (_kind, prepare, { changed }) => {
    const reader = prepare(reusableReader());
    const own = reader.next;
    await expectBothRecorded(createFrom(async () => ({ [Symbol.asyncIterator]: () => reader })));
    expect(reader.next !== own).toBe(changed);
  });

  it("when they get the same reader, with a new next() for each call", async () => {
    const reader = reusableReader();
    const create = createFrom(async () => {
      const unread = [...events];
      reader.next = async () => (unread.length > 0 ? { done: false, value: unread.shift() } : { done: true, value: undefined });
      return { [Symbol.asyncIterator]: () => reader };
    });
    await expectBothRecorded(create);
  });

  const stream = {
    async *[Symbol.asyncIterator]() {
      yield* events;
    },
  };

  it("when they get the same stream", async () => {
    await expectBothRecorded(createFrom(async () => stream));
  });

  it("when they get the same stream without a promise around it", async () => {
    await expectBothRecorded(createFrom(() => stream));
  });
});

const sameStream = (first: AsyncIterable<any>) => first;
const handsOnItsReader = (first: AsyncIterable<any>) => ({ [Symbol.asyncIterator]: () => first[Symbol.asyncIterator]() });

it.each<{ second: string; from: typeof sameStream; readsIn: string; wrap?: () => typeof wrapCreate }>([
  { second: "the same stream", from: sameStream, readsIn: "second call" },
  { second: "a stream that hands on its reader", from: handsOnItsReader, readsIn: "first call" },
  {
    second: "the same stream through another copy of Struct",
    from: sameStream,
    readsIn: "second call",
    wrap: () => otherCopy.wrapCreate,
  },
  {
    second: "a stream that hands on its reader, through another copy of Struct",
    from: handsOnItsReader,
    readsIn: "first call",
    wrap: () => otherCopy.wrapCreate,
  },
])("a call the app hasn't read yet and a second one that gets $second are both recorded", async ({ from, readsIn, wrap }) => {
  const { spanExporter } = await setupBoth();
  const contexts: unknown[] = [];
  const stream = {
    async *[Symbol.asyncIterator]() {
      contexts.push(getSessionId());
      yield* events;
    },
  };
  const first = await runWithContext({ sessionId: "first call" }, createFrom(async () => stream, wrap && [wrap()]));
  const second = await runWithContext({ sessionId: "second call" }, createFrom(async () => from(first)));
  for (const answer of [second, first]) {
    const pieces = [];
    for await (const piece of answer) pieces.push(piece);
    expect(pieces).toEqual(events);
  }
  const recorded = spanExporter.getFinishedSpans().map((span) => span.attributes["gen_ai.conversation.id"]);
  expect(recorded.sort()).toEqual(["first call", "second call"]);
  expect(contexts[0]).toBe(readsIn);
});

/** Every call gets a new stream that hands out the same reader. */
function oneReader(open: () => Reader): () => AsyncIterable<any> {
  const reader = open();
  return () => ({ [Symbol.asyncIterator]: () => reader });
}

/** Every call gets the same stream, which opens a new reader each time. */
function oneStream(open: () => Reader): () => AsyncIterable<any> {
  const stream = { controller: new AbortController(), [Symbol.asyncIterator]: open };
  return () => stream;
}

/** Struct's `stream()` of a LangChain model whose own one resolves to `answer()`. */
function langchainFrom(answer: () => AsyncIterable<any>, sdk: StructSDK): Create {
  class BaseChatModel {
    async stream() {
      return answer();
    }
  }
  langchain.patchChatModelsCopy(sdk, { BaseChatModel });
  return () => new BaseChatModel().stream();
}

const promised = <T>(answer: () => T) => async () => answer();
const bothCopies = () => [wrapCreate, otherCopy.wrapCreate];

describe.each<{ calls: string; from(open: () => Reader, sdk: StructSDK): Create; recorded?: boolean }>([
  {
    calls: "calls, one after the other, that get the same reader",
    from: (open) => createFrom(promised(oneReader(open))),
  },
  {
    calls: "calls, one after the other, that get the same stream",
    from: (open) => createFrom(promised(oneStream(open))),
  },
  {
    calls: "calls, through two copies of Struct in turn, that get the same reader",
    from: (open) => createFrom(promised(oneReader(open)), bothCopies()),
  },
  {
    calls: "calls, through two copies of Struct in turn, that get the same stream",
    from: (open) => createFrom(promised(oneStream(open)), bothCopies()),
  },
  {
    calls: "calls, one after the other, that get the same stream without a promise around it",
    from: (open) => createFrom(oneStream(open)),
  },
  {
    calls: "LangChain calls, one after the other, that get the same stream",
    from: (open, sdk) => langchainFrom(oneStream(open), sdk),
    recorded: false,
  },
])("many $calls", ({ from, recorded = true }) => {
  const sessions = Array.from({ length: 50 }, (_, call) => `session ${call}`);

  function stackDepth(): number {
    const limit = Error.stackTraceLimit;
    Error.stackTraceLimit = Infinity;
    const depth = new Error().stack!.split("\n").length;
    Error.stackTraceLimit = limit;
    return depth;
  }

  it.each<{ how: string; app: (reader: Reader) => Promise<unknown>; fails?: boolean }>([
    { how: "reads to the end", app: async (reader) => { for await (const _ of reader); } },
    { how: "leaves early", app: async (reader) => { for await (const _ of reader) break; } },
    {
      how: "gets an error from a read",
      app: async (reader) => {
        await reader.next();
        expect(await reader.next().catch(String)).toBe("Error: connection lost");
      },
      fails: true,
    },
  ])("the app $how: each read has one layer and its own call's context, and finished calls are freed", async ({ app, fails }) => {
    const { sdk, spanExporter } = await setupBoth();
    const reads: Array<{ session?: string; depth: number }> = [];
    const open = () => {
      const reader = reusableReader();
      const { next, return: reset } = reader;
      reader.next = async () => {
        reads.push({ session: getSessionId(), depth: stackDepth() });
        const read = await next();
        if (!fails || read.value === events[0]) return read;
        await reset!();
        throw new Error("connection lost");
      };
      return reader;
    };
    const create = from(open, sdk);

    const call = async (sessionId: string): Promise<WeakRef<object>> => {
      // Part of the call's context, so it stays in memory for as long as Struct keeps that.
      const pendingToolCalls = {};
      const stream = await runWithContext({ sessionId, pendingToolCalls }, create);
      await app(stream[Symbol.asyncIterator]() as Reader);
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
    const spans = spanExporter.getFinishedSpans();
    expect(spans.map((span) => span.attributes["gen_ai.conversation.id"])).toEqual(recorded ? sessions : []);

    await wait(20);
    setFlagsFromString("--expose-gc");
    runInNewContext("gc")();
    // The reader or the stream keeps one call, and a span export keeps the call that started it.
    expect(contexts.filter((context) => context.deref()).length).toBeLessThan(5);
  });
});
