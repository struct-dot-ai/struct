/**
 * An app reads a model's answer through the reader its AI package made. With Struct on, it gets a
 * stand-in that inherits from that reader. The first cases run on a 0.x/oldest-line and current
 * supported release of each package, without Struct and then with it. For `@langchain/core`, the
 * 0.3 fixture runs on 0.3.80 (the first patched 0.3 release) rather than unpatched 0.3.0; no
 * separate <0.3.80 fixture is kept in the dev tree while `peerDependencies` retains `>=0.3.0`.
 */
import { randomUUID } from "node:crypto";
import { getEventListeners } from "node:events";
import { createServer, type Server } from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import { setTimeout as wait } from "node:timers/promises";
import { types } from "node:util";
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
  if (!reader || reader === Object.prototype) return [];
  return [...new Set([...Reflect.ownKeys(reader).map(String), ...offers(Object.getPrototypeOf(reader))])].sort();
}

describe.each([
  ...anthropicCalls("@anthropic-ai/sdk 0.30", "@anthropic-ai/sdk"),
  ...anthropicCalls("@anthropic-ai/sdk 1.25", "anthropic-v1"),
  ...anthropicCalls("@anthropic-ai/sdk 1.25, with its own tracing on,", "anthropic-v1", {
    openTelemetry: { tracerProvider: new BasicTracerProvider() },
  }),
  ...langchainCalls("@langchain/core 0.3.80", "langchain-core-v0"),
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
    const span = await expectSame(async (reader) => [(await reader.next()).value, ...(await read(reader))].map(contentOf));
    expect(span.status.code).toBe(SpanStatusCode.OK);
  });

  it("reads one piece by hand and leaves the loop early", async () => {
    const span = await expectSame(async (reader) => {
      const pieces = [(await reader.next()).value, ...(await read(reader, { leaveAfter: 1 }))];
      return { pieces: pieces.map(contentOf), readOn: await reader.next().catch(String) };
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
      const found = { offered: offers(reader), listed: Object.keys(stream) };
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

it("a model may give no generator, or one that won't say what it has", async () => {
  const contexts: unknown[] = [];
  const generator = new Proxy(newReader({ onRead: () => contexts.push(isGenAiSuppressed()) }), { has: broken });
  class BaseChatModel {
    _streamIterator(gives: unknown) {
      return gives as Reader;
    }
  }
  langchain.patchChatModelsCopy((await setupBoth()).sdk, { BaseChatModel });
  expect(await read(new BaseChatModel()._streamIterator(generator))).toEqual(events);
  expect(new Set(contexts)).toEqual(new Set([true]));
  expect(new BaseChatModel()._streamIterator(undefined)).toBe(undefined);
});

const lost = new Error("connection lost");

/**
 * With `fails`, the second read fails. With `atOnce`, a reader's methods don't answer with a promise,
 * and with `ownKind` with one whose `then()` returns nothing. `returns` is what `return()` gives.
 */
type Behavior = { fails?: boolean; atOnce?: boolean; ownKind?: boolean; onRead?: () => void; returns?: unknown };

class OwnKind extends Promise<unknown> {
  override then(...uses: any[]): never {
    return void super.then(...uses) as never;
  }
}

/** Reads `events`, and starts again once a call is done with it, so that the next one can use it. */
function newReader({ fails, atOnce, ownKind, onRead, returns }: Behavior = {}): Reader {
  let at = 0;
  const end = () => ((at = 0), { done: true, value: undefined });
  const read = () => {
    onRead?.();
    if (at === events.length) return end();
    if (!fails || at === 0) return { done: false, value: events[at++] };
    end();
    throw lost;
  };
  const later = async (step: () => unknown) => step();
  const answer = (step: () => unknown): any => (atOnce ? step() : ownKind ? OwnKind.resolve(later(step)) : later(step));
  return {
    next: () => answer(read),
    // `for await` doesn't ask for `done` here.
    return: (value) => (returns ? (end(), returns) : answer(() => (end(), { value }))) as never,
    throw: (error) =>
      answer(() => {
        end();
        throw error;
      }),
    [Symbol.asyncIterator]() {
      return this;
    },
  };
}

/** An app that loops over the rest of `reader` gets another one for it. */
const givesAnother = (reader: Reader): Reader => ({ ...reader, [Symbol.asyncIterator]: () => ({ ...reader }) });

const streamOver = (open: () => Reader) => ({ controller: new AbortController(), [Symbol.asyncIterator]: open });

/** Nothing can take the place of this method. */
const locked = <T extends object>(target: T, name: PropertyKey): T =>
  Object.defineProperty(target, name, { value: (target as any)[name], writable: false, configurable: false });

/** How often the app opened a stream through another tracer's wrapper. */
let tracerCalls = 0;

/** Another tracer wraps what opens the stream, or more. Like dd-trace, it copies what is on each function. */
function traced(stream: Stream, names: PropertyKey[] = [Symbol.asyncIterator]): Stream {
  for (const name of names) {
    const own = (stream as any)[name];
    const opens = Number(name === Symbol.asyncIterator);
    const wrapper = (...args: unknown[]) => ((tracerCalls += opens), own.apply(stream, args));
    (stream as any)[name] = Object.assign(wrapper, own);
  }
  return stream;
}

const promised = <T>(answer: () => T) => async () => answer();
const direct: typeof promised = (answer) => answer as never;

/** Another copy of Struct, as when one part of an app imports it and another requires it. */
let otherCopy: typeof import("../../src/integrations/anthropic.js");
let otherLangchain: typeof langchain;

beforeAll(async () => {
  vi.resetModules();
  otherCopy = await import("../../src/integrations/anthropic.js");
  otherLangchain = await import("../../src/integrations/langchain.js");
  expect(otherCopy.wrapCreate).not.toBe(wrapCreate);
  expect(otherLangchain.patchStreamCopy).not.toBe(langchain.patchStreamCopy);
});

/**
 * Struct's `messages.create()` over a package whose own one returns `answer()`. The calls go
 * through each of the copies of Struct in `wraps` in turn.
 */
function createFrom(answer: () => unknown, wraps = [wrapCreate]): () => Promise<Stream> {
  const creates = wraps.map((wrap) => wrap(answer as never) as (params: object) => Promise<Stream>);
  let calls = 0;
  return () => creates[calls++ % creates.length]!({ model: "claude-x", stream: true });
}

const firstEvent = { "gen_ai.response.id": "msg_1", "gen_ai.usage.input_tokens": 7 };
/** With `byHand`, the app reads one event by hand and then loops over the rest. */
type Ending = { leaveAfter?: number; throws?: boolean; fails?: boolean; byHand?: boolean };
const endings: (Ending & { how: string; recorded: object })[] = [
  { how: "reads to the end", recorded: { ...firstEvent, "gen_ai.usage.output_tokens": 3 } },
  { how: "leaves early", leaveAfter: 2, recorded: firstEvent },
  { how: "throws into it", throws: true, recorded: { "gen_ai.usage.input_tokens": 7 } },
  { how: "gets an error from a read", fails: true, recorded: { "gen_ai.usage.input_tokens": 7 } },
];

/** What an app gets from `events` that way. */
const expected = ({ leaveAfter, throws, fails }: Ending) => (throws || fails ? [events[0], lost] : events.slice(0, leaveAfter));

/** What an app gets from `stream`: its events, up to `leaveAfter` of them, and any error. */
async function read(stream: Stream, { leaveAfter, throws, byHand }: Ending = {}): Promise<unknown[]> {
  const got: unknown[] = [];
  try {
    if (throws || byHand) {
      const reader = stream[Symbol.asyncIterator]() as Reader;
      got.push((await reader.next()).value);
      if (throws) await reader.throw!(lost);
      stream = reader;
    }
    for await (const event of stream) if (got.push(event) === leaveAfter) break;
  } catch (error) {
    got.push(error);
  }
  return got;
}

const broken = (): never => {
  throw new Error("broken");
};
const unasked = (behavior: Behavior) => streamOver(() => new Proxy(newReader(behavior), { has: broken }));
const readerless = (given: unknown = 5) => streamOver(() => given as never);
const brokenCalls = [undefined, {}, { get follow() { return broken(); } }, { follow: broken, end: broken }, { follow: () => ({}) }];

const FOLLOWED = Symbol.for("@struct-ai/sdk.followedStream/1");
/** Puts a record on `own` that isn't Struct's. */
const forged = <T extends () => unknown>(own: T, record: object): T =>
  Object.assign(own, { [FOLLOWED]: Object.defineProperties({ self: own, own, calls: new Set() }, Object.getOwnPropertyDescriptors(record)) });
const withRecord = (behavior: Behavior, record: object) => streamOver(forged(() => newReader(behavior), record));
/** A set with methods of its own, and all of them fail. */
const brokenSet = () => Object.defineProperties(new Set(), Object.fromEntries(Reflect.ownKeys(Set.prototype).map((name) => [name, { get: broken }])));

describe.each<[string, (behavior: Behavior) => unknown, { inputTokens: unknown[]; others?: number }]>([
  ["without a promise, and next() answers at once", (behavior) => streamOver(() => newReader({ ...behavior, atOnce: true })), { inputTokens: [] }],
  ["in a promise, and next() answers at once", async (behavior) => streamOver(() => newReader({ ...behavior, atOnce: true })), { inputTokens: [7] }],
  ["without a promise, and next() answers with its own kind of promise", (behavior) => streamOver(() => newReader({ ...behavior, ownKind: true })), { inputTokens: [] }],
  ["in a promise, and next() answers with its own kind of promise", async (behavior) => streamOver(() => newReader({ ...behavior, ownKind: true })), { inputTokens: [7] }],
  ["in a promise, and looking up throw() on its reader fails", async (behavior) => streamOver(() => Object.defineProperty(newReader(behavior), "throw", { get: broken })), { inputTokens: [7] }],
  ["without a promise, and asking what its reader has fails", unasked, { inputTokens: [] }],
  ["in a promise, and asking what its reader has fails", async (behavior) => unasked(behavior), { inputTokens: [7] }],
  ["without a promise, and its reader is a number", () => readerless(), { inputTokens: [] }],
  ["in a promise, and its reader is a number", async () => readerless(), { inputTokens: [undefined] }],
  ["in a promise, and its reader is null", async () => readerless(null), { inputTokens: [undefined] }],
  ["in a promise, and opening it fails", async () => streamOver(broken), { inputTokens: [undefined] }],
  ["in a promise, and it is sealed", async (behavior) => Object.seal(streamOver(() => newReader(behavior))), { inputTokens: [7] }],
  ["in a promise, with a forged record and calls that don't work", async (behavior) => withRecord(behavior, { calls: new Set(brokenCalls) }), { inputTokens: [7], others: brokenCalls.length }],
  ["in a promise, with a record whose calls aren't a Set", async (behavior) => withRecord(behavior, { calls: [{}] }), { inputTokens: [7] }],
  ["in a promise, with a record whose calls only look like a Set", async (behavior) => withRecord(behavior, { calls: Object.create(Set.prototype) }), { inputTokens: [7] }],
  ["in a promise, with a record whose Set is broken", async (behavior) => withRecord(behavior, { calls: brokenSet() }), { inputTokens: [7] }],
  ["in a promise, with a record whose Set is broken, and opening it fails", async () => streamOver(forged(() => { throw lost; }, { calls: brokenSet() })), { inputTokens: [undefined] }],
  ["in a promise, with a record whose calls can't be looked up", async (behavior) => withRecord(behavior, { get calls() { return broken(); } }), { inputTokens: [7] }],
  ["in a promise, with a record that can't open the stream", async (behavior) => withRecord(behavior, { own: {} }), { inputTokens: [7] }],
  ["in a promise, with another stream's record", async (behavior) => withRecord(behavior, { self: broken, own: broken }), { inputTokens: [7] }],
])("create() returns a stream %s", (_kind, answer, { inputTokens, others = 0 }) => {
  it.each(endings)("the app $how as it does without Struct", async (ending) => {
    const create = createFrom(() => answer({ fails: ending.fails }));
    const withoutStruct = await read(await create(), ending);
    const { spanExporter } = await setupBoth();
    const stream = await create();
    expect(await read(stream, ending)).toEqual(withoutStruct);
    expect(spanExporter.getFinishedSpans().map((span) => span.attributes["gen_ai.usage.input_tokens"])).toEqual(inputTokens);
    expect(left([stream], [(stream as any).controller])).toBe(others);
  });
});

/** The errors that `use` leaves to nobody. Node stops an app at the first by default. */
async function unhandledIn(use: () => Promise<void>): Promise<unknown[]> {
  const errors: unknown[] = [];
  const listeners = process.rawListeners("unhandledRejection") as NodeJS.UnhandledRejectionListener[];
  process.removeAllListeners("unhandledRejection").on("unhandledRejection", (error) => errors.push(error));
  try {
    await use();
    await wait(5);
  } finally {
    process.removeAllListeners("unhandledRejection");
    for (const listener of listeners) process.on("unhandledRejection", listener);
  }
  return errors;
}

describe.each<[string, typeof promised]>([
  ["without a promise", direct],
  ["in a promise", promised],
])("the reader of a stream %s", (_how, wrap) => {
  class OwnPromise extends Promise<unknown> {}
  const ended = { done: true };
  const thenable = { then: (use: any) => void use(ended) };
  it.each<[string, () => unknown]>([
    ["whose then() returns nothing", () => thenable],
    ["whose then() can be looked up only once", (looked = false) => ({ get then() { return looked ? broken() : ((looked = true), thenable.then); } })],
    ["whose prototype can't be looked up", () => new Proxy(thenable, { getPrototypeOf: broken })],
  ])("gets what the app sends, in the call's context, and the app gets its answers, such as something %s", async (_what, thrown) => {
    await setupBoth();
    const received: unknown[] = [];
    // Struct can't read whether next() has answered the end.
    const next = OwnPromise.resolve({ get done() { return broken(); } });
    const answers: any = { next, return: ended, throw: thrown() };
    const results: any = { next: await next, return: ended, throw: ended };
    const again = vi.fn(newReader);
    const reader: any = { [Symbol.asyncIterator]: () => again() };
    for (const name in answers) reader[name] = (...args: unknown[]) => (received.push([name, getSessionId(), ...args]), answers[name]);
    const stream = streamOver(() => reader);
    const create = createFrom(wrap(() => stream));
    // An app may copy the methods to a reader of its own.
    const opened: any = { ...(await runWithContext({ sessionId: "the call" }, create))[Symbol.asyncIterator]() };
    for (const name in answers) {
      const answer = opened[name]("sent");
      if (name !== "throw") expect([answer instanceof OwnPromise, answer === ended]).toEqual([name === "next", name === "return"]);
      expect(await answer).toBe(results[name]);
    }
    expect(left([stream])).toBe(0);
    expect(received).toEqual(Object.keys(answers).map((name) => [name, "the call", "sent"]));
    expect(await read(opened)).toEqual(events);
    expect(again).toHaveBeenCalledTimes(1);
  });

  it.each<[string, () => unknown, unknown[]]>([
    ["isn't a promise", () => ({ then: (_use: unknown, fail: any) => void fail(lost) }), []],
    ["is a promise of its own kind", () => OwnKind.reject(lost), [lost]],
  ])("may give a failed answer that the app never awaits: Node reports it as without Struct if it %s", async (_what, next, reported) => {
    const create = createFrom(wrap(() => streamOver(() => ({ ...newReader(), next: next as never }))));
    const unawaited = async () => void (await create())[Symbol.asyncIterator]().next();
    expect(await unhandledIn(unawaited)).toEqual(reported);
    await setupBoth();
    expect(await unhandledIn(unawaited)).toEqual(reported);
  });

  it.each<[string, () => unknown, unknown[]]>([
    ["isn't a promise", () => ({ then: (_use: unknown, fail: any) => void fail(lost) }), []],
    ["is a promise", () => Promise.reject(lost), [lost]],
  ])("may give that to two calls, through two copies of Struct: Node reports it as without Struct if it %s", async (_what, next, reported) => {
    const stream = streamOver(() => ({ ...newReader(), next: next as never }));
    const create = createFrom(wrap(() => stream), [wrapCreate, otherCopy.wrapCreate]);
    const unawaited = async () => {
      await create();
      void (await create())[Symbol.asyncIterator]().next();
    };
    expect(await unhandledIn(unawaited)).toEqual(reported);
    await setupBoth();
    expect(await unhandledIn(unawaited)).toEqual(reported);
  });

  it("gives the app its answers even if Struct's own code for them fails", async () => {
    await setupBoth();
    const stream = await createFrom(wrap(() => streamOver(newReader)))();
    const fault = vi.spyOn(types, "isPromise").mockImplementation(broken as never);
    try {
      expect(await read(stream)).toEqual(events);
      expect(fault).toHaveBeenCalled();
    } finally {
      fault.mockRestore();
    }
  });

  it("may give something that is only like a promise: the app can use all it has", async () => {
    class Query {
      #answer = Promise.resolve(ended);
      id = "query";
      then(...uses: any[]) {
        return this.#answer.then(...uses);
      }
      catch(use: any) {
        return this.#answer.catch(use);
      }
      finally(use: any) {
        return this.#answer.finally(use);
      }
    }
    const create = createFrom(wrap(() => streamOver(() => newReader({ returns: new Query() }))));
    const use = async () => {
      const given: any = (await create())[Symbol.asyncIterator]().return!();
      const last = vi.fn();
      return [given instanceof Query, given.id, await given, await given.catch(broken), await given.finally(last), last.mock.calls];
    };
    const withoutStruct = await use();
    await setupBoth();
    expect(await use()).toEqual(withoutStruct);
  });

  it.each<[string, PropertyDescriptor]>([
    ["is a number", { value: 5 }],
    ["gives a number", { value: () => 5 }],
    ["gives null", { value: () => null }],
    ["fails", { value: broken }],
    ["can't be looked up", { get: broken }],
  ])("may have a [Symbol.asyncIterator] that %s: a loop over the rest gets the same error", async (_what, opener) => {
    await setupBoth();
    const stream = () => streamOver(() => Object.defineProperty(newReader(), Symbol.asyncIterator, opener));
    expect(await read(await createFrom(wrap(stream))(), { byHand: true })).toEqual(await read(stream(), { byHand: true }));
  });

  it("may have only next(), and answer at once", async () => {
    await setupBoth();
    const answer = { done: false, value: events[0] };
    const create = createFrom(wrap(() => streamOver(() => ({ next: () => answer }) as never)));
    const opened: any = (await create())[Symbol.asyncIterator]();
    expect(opened.next()).toBe(answer);
    expect(Symbol.asyncIterator in opened).toBe(false);
    expect(await opened.return("sent")).toEqual({ done: true, value: "sent" });
    await expect(opened.throw(lost)).rejects.toBe(lost);
  });
});

it("a call whose stream won't open ends with that error, and the others on that stream go on", async () => {
  const { spanExporter } = await setupBoth();
  const readers = [newReader(), newReader()];
  const open = vi.fn(() => readers.pop() ?? broken());
  const stream = streamOver(open);
  const create = createFrom(async () => stream);
  const first = (await create())[Symbol.asyncIterator]() as Reader;
  const second = await create();
  expect(await read(first)).toEqual(events);
  const opened = second[Symbol.asyncIterator]() as Reader;
  expect(await read(await create())).toEqual([new Error("broken")]);
  expect(await read(opened)).toEqual(events);
  expect(open).toHaveBeenCalledTimes(3);
  const { OK, ERROR } = SpanStatusCode;
  expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual([OK, ERROR, OK]);
});

/** How often `then` was looked up and called on each object that `onlyOnce` made. */
let asked: { lookUps: number; calls: number }[] = [];

/** Gives `on` a `then()` that works only once. Without `then`, looking it up fails. */
function onlyOnce(then?: (use: any, fail: any) => unknown, on: object = {}): object {
  const count = { lookUps: 0, calls: 0 };
  asked.push(count);
  return Object.defineProperty(on, "then", {
    get() {
      if (count.lookUps++ || !then) return broken();
      return (use: unknown, fail: unknown) => (count.calls++ ? broken() : then(use, fail));
    },
  });
}

/** What a `return()` may give. */
const oddReturns: [string, () => object][] = [
  ["an object whose then() can't be looked up", () => onlyOnce()],
  ["a promise of its own kind whose then() fails", () => onlyOnce(broken, new OwnKind(() => undefined))],
  ["an object whose then() answers and then fails", () => onlyOnce((use) => (use({ done: true }), broken()))],
  ["an object whose then() gives an error and then fails", () => onlyOnce((_use, fail) => (fail(lost), broken()))],
];

/** The app's reader of `stream`, once it has read one event. */
async function readOne(stream: Stream): Promise<Reader> {
  const reader = stream[Symbol.asyncIterator]() as Reader;
  await reader.next();
  return reader;
}

describe.each(oddReturns)("calls that share a stream whose return() gives %s", (_what, gives) => {
  it.each<[string, (stream: Stream) => Promise<unknown>]>([
    ["leaves a loop early", (stream) => read(stream, { leaveAfter: 1 })],
    ["calls return() and awaits it", async (stream) => (await readOne(stream)).return!()],
    ["calls return() and never awaits it", async (stream) => void (await readOne(stream)).return!()],
  ])("end as they do for the app when it %s", async (_how, leave) => {
    const stream = streamOver(() => newReader({ returns: gives() }));
    const withoutStruct = await Promise.allSettled([leave(stream)]);
    asked = [];
    const [answer] = await Promise.allSettled([gives()]);
    const [once] = asked.splice(0);
    const { spanExporter } = await setupBoth();
    const contexts: Array<WeakRef<object>> = [];
    const unhandled = await unhandledIn(async () => {
      for (const session of sessions) {
        contexts.push(await callIn(session, createFrom(async () => stream), async () => {
          expect(await Promise.allSettled([leave(stream)])).toEqual(withoutStruct);
        }));
      }
    });
    expect(unhandled).toEqual([]);
    expect(asked).toEqual(sessions.map(() => once));
    expect(left([stream], [stream.controller])).toBe(0);
    stream.controller.abort();
    const status = answer!.status === "rejected" ? SpanStatusCode.ERROR : SpanStatusCode.OK;
    expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual(sessions.map(() => status));
    await expectFreed(contexts);
  });
});

it("leaves a stream alone whose request was aborted before the app got it", async () => {
  await setupBoth();
  const stream = streamOver(newReader);
  stream.controller.abort();
  expect((await createFrom(async () => stream)())[Symbol.asyncIterator]).toBe(newReader);
});

it("a call whose abort reason can't be read ends as aborted", async () => {
  const { spanExporter } = await setupBoth();
  const listeners: Array<() => void> = [];
  const signal = {
    addEventListener: (_event: string, listener: () => void) => listeners.push(listener),
    removeEventListener: () => undefined,
    get reason() {
      return broken();
    },
  };
  await createFrom(async () => ({ ...streamOver(newReader), controller: { signal } }))();
  for (const listener of listeners) expect(listener).not.toThrow();
  expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual([SpanStatusCode.ERROR]);
});

const handsOnItsReader = (first: Stream) => ({ [Symbol.asyncIterator]: () => first[Symbol.asyncIterator]() });

it.each<[string, (first: Stream) => Stream, string, () => typeof wrapCreate]>([
  ["the same stream", (first) => first, "second call", () => wrapCreate],
  ["the same stream, through another copy of Struct", (first) => first, "second call", () => otherCopy.wrapCreate],
  ["the same stream, once another tracer has wrapped it", traced, "first call", () => wrapCreate],
  ["a stream that hands on its reader", handsOnItsReader, "first call", () => wrapCreate],
  ["a stream that hands on its reader, through another copy of Struct", handsOnItsReader, "first call", () => otherCopy.wrapCreate],
])("a call the app hasn't read yet and a second one that gets %s are both recorded", async (_second, from, readsIn, copy) => {
  const { spanExporter } = await setupBoth();
  const contexts: unknown[] = [];
  const stream = streamOver(() => newReader({ onRead: () => contexts.push(getSessionId()) }));
  const first = await runWithContext({ sessionId: "first call" }, createFrom(async () => stream, [copy()]));
  const second = await runWithContext({ sessionId: "second call" }, createFrom(async () => from(first)));
  expect(await read(second)).toEqual(events);
  expect(await read(first)).toEqual(events);
  const recorded = spanExporter.getFinishedSpans().map((span) => span.attributes["gen_ai.conversation.id"]);
  expect(recorded.sort()).toEqual(["first call", "second call"]);
  expect(contexts[0]).toBe(readsIn);
});

/** LangChain's stream class, as far as Struct uses it. LangChain's own can't be read again once it has ended. */
class ReusableStream {
  generator!: Reader;
  static fromAsyncGenerator(generator: Reader): Stream {
    return Object.assign(new ReusableStream(), { generator });
  }
  next() {
    return this.generator.next();
  }
  return(value?: unknown) {
    return this.generator.return!(value);
  }
  async throw(error: unknown): Promise<never> {
    await this.generator.return!();
    throw error;
  }
  [Symbol.asyncIterator]() {
    return this;
  }
}

interface SharedLangchain {
  /** `call()` is a chain's `stream()`, not a model's. */
  chain?: boolean;
  /** The calls go through each copy of Struct in turn. */
  copies?: number;
  /** Whether LangChain reports the end of a run before the last read has answered. */
  ends?: boolean;
  streamFrom?: (generator: Reader) => Stream;
  /** What happens to the stream in every call, before Struct sees it. */
  wrap?: (stream: Stream) => Stream;
}

/** `call()` is LangChain's `model.stream()`, or a chain's. Every call gets one stream. */
function sharedLangchain(sdk: StructSDK, behavior: Behavior, options: SharedLangchain = {}) {
  const { chain = false, copies = 1, ends = true, wrap = (stream) => stream } = options;
  const { streamFrom = (generator) => ReusableStream.fromAsyncGenerator(generator) } = options;
  const handler = langchain.getLangchainHandler()!;
  const source = newReader(behavior);
  const runs: string[] = [];
  const reportEnd = () => runs.splice(0).forEach((run) => handler.handleLLMEnd({ generations: [] } as never, run));
  let signalOfCall: unknown;
  const generator = {
    ...source,
    get signal() {
      return signalOfCall;
    },
    async next() {
      try {
        const answer = await source.next();
        if (answer.done && ends) reportEnd();
        return answer;
      } catch (error) {
        runs.splice(0).forEach((run) => handler.handleLLMError(error as Error, run));
        throw error;
      }
    },
    // LangChain reports nothing when an app stops a stream early.
    return: (value: unknown) => (runs.splice(0), source.return!(value)),
  };
  langchain.patchStreamCopy(sdk, { IterableReadableStream: ReusableStream });
  const stream = streamFrom(generator);
  const models = [langchain, otherLangchain].slice(0, copies).map((copy) => {
    class BaseChatModel {
      async stream(signal?: unknown): Promise<Stream> {
        signalOfCall = signal;
        runs.push(randomUUID());
        handler.handleChatModelStart({ id: ["ChatAnthropic"] } as never, [[]], runs.at(-1)!);
        return wrap(stream);
      }
    }
    (chain ? copy.patchRunnablesCopy : copy.patchChatModelsCopy)(sdk, { BaseChatModel });
    return new BaseChatModel();
  });
  let calls = 0;
  const call = (signal?: unknown) => models[calls++ % copies]!.stream(signal);
  return { handler, stream, generator, reportEnd, call };
}

type Calls = (behavior: Behavior, copies: number, sdk: StructSDK) => () => Promise<Stream>;

const anthropicGets = (from: (behavior: Behavior) => () => Stream, wrap = promised): Calls => (behavior, copies) =>
  createFrom(wrap(from(behavior)), [wrapCreate, otherCopy.wrapCreate].slice(0, copies));
const langchainGets = (options: SharedLangchain): Calls => (behavior, copies, sdk) =>
  sharedLangchain(sdk, behavior, { copies, ...options }).call;

const manyCalls = 50;
const sessions = Array.from({ length: manyCalls }, (_, call) => `session ${call}`);
const tracedInEveryCall = (manyCalls * (manyCalls + 1)) / 2;

/** `use` gets the stream that `open` gives in a session. The result refers to a part of that call's context. */
async function callIn(sessionId: string, open: () => Promise<Stream>, use: (stream: Stream) => Promise<void>): Promise<WeakRef<object>> {
  const pendingToolCalls = {};
  await use(await runWithContext({ sessionId, pendingToolCalls }, open));
  return new WeakRef(pendingToolCalls);
}

/** Struct keeps no more than a few of these contexts. A span export keeps the call that started it. */
async function expectFreed(contexts: Array<WeakRef<object>>): Promise<void> {
  await wait(20);
  setFlagsFromString("--expose-gc");
  const collect = runInNewContext("gc");
  // The first collection may only finish one that was under way, and keep what was in use when that began.
  await vi.waitFor(() => {
    collect();
    expect(contexts.filter((context) => context.deref()).length).toBeLessThan(5);
  });
}

describe.each([
  ["one copy of Struct", 1],
  ["two copies of Struct in turn", 2],
])("many calls through %s, one after the other", (_how, copies) => {
  // The other tracer has wrapped the stream once in the first call, twice in the second and 50 times in the last.
  describe.each<[string, Calls, { tracerOpens?: number; tracerReads?: boolean; layers?: number; records?: "answers" | "calls" | "nothing"; canEndRuns?: boolean; byHand?: boolean }]>([
    ["the same reader", anthropicGets((behavior, reader = newReader(behavior)) => () => streamOver(() => reader)), {}],
    ["the same reader, which is frozen", anthropicGets((behavior, reader = Object.freeze(newReader(behavior))) => () => streamOver(() => reader)), {}],
    ["the same stream", anthropicGets((behavior, stream = streamOver(() => newReader(behavior))) => () => stream), {}],
    ["the same stream, which another tracer wraps in each", anthropicGets((behavior, stream = streamOver(() => newReader(behavior))) => () => traced(stream)), { tracerOpens: tracedInEveryCall }],
    ["the same stream, without a promise", anthropicGets((behavior, stream = streamOver(() => newReader(behavior))) => () => stream, direct), { records: "nothing" }],
    ["the same LangChain stream", langchainGets({}), { layers: 2, records: "calls" }],
    ["the same LangChain stream, which another tracer wraps in each", langchainGets({ wrap: (stream) => traced(stream, [Symbol.asyncIterator, "next", "return"]) }), { tracerOpens: tracedInEveryCall, tracerReads: true, layers: 2, records: "calls" }],
    // The app stopping early isn't seen on that generator, so the run stays open, as it did before.
    ["the same LangChain stream, whose generator Struct doesn't know", langchainGets({ streamFrom: (generator) => Object.assign(new ReusableStream(), { generator }) }), { records: "calls", canEndRuns: false }],
    ["a LangChain stream with the same separate reader", langchainGets({ streamFrom: (generator) => streamOver(() => generator) }), { records: "calls", canEndRuns: false }],
    ["a stream whose reader gives another one for the rest", anthropicGets((behavior, stream = streamOver(() => givesAnother(newReader(behavior)))) => () => stream), { byHand: true }],
    ["that stream, without a promise", anthropicGets((behavior, stream = streamOver(() => givesAnother(newReader(behavior)))) => () => stream, direct), { records: "nothing", byHand: true }],
    ["a LangChain stream whose reader gives another one for the rest", langchainGets({ streamFrom: (generator) => streamOver(() => givesAnother(generator)) }), { records: "calls", canEndRuns: false, byHand: true }],
    ["the same LangChain stream, whose next() can't be replaced", langchainGets({ streamFrom: (generator) => locked(ReusableStream.fromAsyncGenerator(generator), "next") }), { layers: 2, records: "calls" }],
    ["a LangChain stream with a next() and a separate reader, whose return() can't be looked up", langchainGets({ streamFrom: (generator) => Object.defineProperty({ next: broken, ...streamOver(() => generator) }, "return", { get: broken }) }), { records: "calls", canEndRuns: false }],
  ])("that get %s", (_shared, from, { tracerOpens = 0, tracerReads = false, layers = 1, records = "answers", canEndRuns = true, byHand }) => {
    it.each(endings)("the app $how: each read has its own call's context, and finished calls are freed", async ({ recorded, ...ending }) => {
      const { sdk, spanExporter } = await setupBoth();
      tracerCalls = 0;
      Error.stackTraceLimit = Infinity;
      /** How many layers of Struct each read goes through, and how deep the stack is, by the session it runs in. */
      const reads: Record<string, { layers: number; depth: number }[]> = {};
      const onRead = () => {
        const stack = new Error().stack!.split("\n");
        const ours = stack.filter((line) => /\bsettle \(/.test(line));
        (reads[String(getSessionId())] ??= []).push({ layers: ours.length, depth: stack.length });
      };
      const create = from({ fails: ending.fails, onRead }, copies, sdk);

      const contexts: Array<WeakRef<object>> = [];
      for (const session of sessions) {
        contexts.push(await callIn(session, create, async (stream) => expect(await read(stream, { ...ending, byHand })).toEqual(expected(ending))));
      }

      expect(Object.keys(reads)).toEqual(sessions);
      const ofEach = Object.values(reads);
      expect(new Set(ofEach.flat().map((one) => one.layers))).toEqual(new Set([layers]));
      // The tracer's own layers pile up.
      if (!tracerReads) expect(new Set(ofEach.map((ofOne) => String(ofOne.map((one) => one.depth)))).size).toBe(1);
      const spans = spanExporter.getFinishedSpans().map((span) => span.attributes);
      const open = (ending.leaveAfter || ending.throws) && !canEndRuns ? sessions.length : 0;
      const answer = records === "answers" ? recorded : {};
      expect(langchain.getLangchainHandler()!.openRuns).toBe(open);
      const closed = records === "nothing" ? [] : sessions.slice(open);
      expect(spans).toMatchObject(closed.map((session) => ({ "gen_ai.conversation.id": session, ...answer })));
      expect(tracerCalls).toBe(tracerOpens);
      await expectFreed(contexts);
    });
  });
});

/** A stream that several calls get. */
interface Shared {
  stream: Stream;
  /** The generator behind LangChain's stream. */
  generator?: object;
  call: (signal?: AbortSignal) => Promise<Stream>;
  /** LangChain reports the end of every open run. */
  reportEnd?: () => void;
}
type From = (sdk: StructSDK, behavior: Behavior, options: SharedLangchain) => Shared;

const sharedAnthropic = (wrap: typeof promised): From => (_sdk, behavior, { streamFrom = (reader) => streamOver(() => reader) }) => {
  const stream = streamFrom(newReader(behavior));
  return { stream, call: createFrom(wrap(() => stream)) };
};
const langchainFrom = (given: SharedLangchain): From => (sdk, behavior, options) => sharedLangchain(sdk, behavior, { ...given, ...options });
const withGenerator = (change: (generator: Reader) => Reader) => ({ streamFrom: (generator: Reader) => ReusableStream.fromAsyncGenerator(change(generator)) });

/** Something that ends the calls on a stream. */
interface Way {
  how: string;
  behavior?: Behavior;
  options?: SharedLangchain;
  happens: (shared: Shared, controllers: AbortController[]) => unknown;
}
const reads: Way[] = endings.map(({ how, recorded, fails, ...ending }) => ({ how: `the app ${how}`, behavior: { fails }, happens: ({ stream }) => read(stream, ending) }));
const [readsToTheEnd, leavesEarly, throwsIntoIt, aReadFails] = reads as [Way, Way, Way, Way];
const noReader: Way[] = [
  { how: "it won't open", options: { streamFrom: () => streamOver(broken) }, happens: ({ stream }) => read(stream) },
  { how: "its reader is a number", options: { streamFrom: () => readerless() }, happens: ({ stream }) => read(stream) },
];
const cantAwait: Way = { how: "the app leaves early, and can't await what return() gives", behavior: { returns: oddReturns[0]![1]() }, happens: ({ stream }) => read(stream, { leaveAfter: 1 }) };
const aborted: Way = { how: "it is aborted", happens: (_shared, controllers) => controllers.forEach((controller) => controller.abort()) };
const lateEnd: Way = {
  how: "LangChain reports the end, after the last read",
  options: { ends: false },
  happens: async ({ stream, reportEnd }) => (await read(stream), reportEnd!()),
};
const noEnd: Way = {
  how: "the app calls return() after the last read, and LangChain doesn't report the end",
  options: { ends: false },
  happens: async ({ stream }) => (await read(stream), (stream as Reader).return!()),
};

/** How many calls Struct's functions still have on `targets`, and how many abort listeners are left. */
function left(targets: unknown[], controllers: AbortController[] = []): number {
  const functions = targets.flatMap((target) => [Symbol.asyncIterator, "next", "return", "throw"].map((name) => target && Object.getOwnPropertyDescriptor(target, name)?.value));
  const calls = functions.map((one) => [...Set.prototype.values.call(one?.[FOLLOWED]?.calls ?? new Set())].length);
  return [...calls, ...controllers.map(({ signal }) => getEventListeners(signal, "abort").length)].reduce((sum, count) => sum + count);
}

describe.each<[string, From, Way[]]>([
  ["Anthropic's stream in a promise", sharedAnthropic(promised), [...noReader, ...reads, cantAwait, aborted]],
  ["Anthropic's stream without a promise", sharedAnthropic(direct), [...noReader, ...reads, cantAwait]],
  ["a LangChain model's stream", langchainFrom({}), [...noReader, ...reads, cantAwait, aborted, lateEnd, noEnd]],
  ["a LangChain model's stream over a frozen generator", langchainFrom(withGenerator(Object.freeze)), [...reads, aborted, lateEnd]],
  ["a LangChain chain's stream", langchainFrom({ chain: true }), [...reads, cantAwait, aborted, lateEnd, noEnd]],
  ["a LangChain chain's stream over a generator with a broken throw()", langchainFrom({ chain: true, ...withGenerator((generator) => Object.defineProperty(generator, "throw", { get: broken })) }), [...reads, aborted, lateEnd, noEnd]],
  ["a LangChain chain's stream over a generator whose next() can't be replaced", langchainFrom({ chain: true, ...withGenerator((generator) => locked(generator, "next")) }), [leavesEarly, throwsIntoIt, noEnd]],
  // Struct can't see an app stop that one early.
  ["a LangChain chain's stream over a frozen generator", langchainFrom({ chain: true, ...withGenerator(Object.freeze) }), [readsToTheEnd, aReadFails, aborted, lateEnd]],
])("many calls that all got %s", (_kind, from, ways) => {
  it.each(ways)("are off it once $how", async ({ behavior = {}, options = {}, happens }) => {
    const shared = from((await setupBoth()).sdk, behavior, options);
    const controllers = sessions.map(() => new AbortController());
    const contexts: Array<WeakRef<object>> = [];
    for (const [n, session] of sessions.entries()) {
      contexts.push(await callIn(session, () => shared.call(controllers[n]!.signal), async () => undefined));
    }
    if ("controller" in shared.stream) controllers.push(shared.stream.controller as AbortController);
    const on = () => left([shared.stream, shared.generator], controllers);
    expect(on()).toBeGreaterThanOrEqual(manyCalls);
    await happens(shared, controllers);
    expect(on()).toBe(0);
    await expectFreed(contexts);
    // The app still has the stream.
    expect(on()).toBe(0);
  });

  it.each<[string, (shared: Shared) => unknown]>([
    ["never reads it", () => undefined],
    ["reads it to the end, and LangChain never reports that", ({ stream }) => read(stream)],
  ])("go with it if the app %s", async (_how, use) => {
    const controllers = sessions.map(() => new AbortController());
    const contexts: Array<WeakRef<object>> = [];
    await (async () => {
      const shared = from((await setupBoth()).sdk, {}, { ends: false });
      for (const [n, session] of sessions.entries()) {
        contexts.push(await callIn(session, () => shared.call(controllers[n]!.signal), async () => undefined));
      }
      await use(shared);
    })();
    await expectFreed(contexts);
    // The app still has the signals.
    expect(controllers).toHaveLength(manyCalls);
  });
});

it.each(["langchain-core-v0", "@langchain/core"])("calls that all get a stream of %s which has ended already are freed", async (library) => {
  const { sdk } = await setupBoth();
  instrumentLangchain(sdk, library);
  const ended = await langchainModel(library).stream("hi");
  await read(ended);
  class BaseChatModel {
    async stream(): Promise<Stream> {
      return ended;
    }
  }
  langchain.patchChatModelsCopy(sdk, { BaseChatModel });
  const contexts: Array<WeakRef<object>> = [];
  for (let call = 0; call < manyCalls; call++) {
    // LangChain's stream can't be read again, with Struct or without it.
    const open = () => new BaseChatModel().stream();
    contexts.push(await callIn(`session ${call}`, open, async (stream) => expect(await read(stream)).toEqual([expect.any(TypeError)])));
  }
  await expectFreed(contexts);
});

describe("LangChain calls that share a stream", () => {
  const { UNSET, OK } = SpanStatusCode;

  it.each([
    ["older", 0],
    ["newer", 1],
  ])("and read it at the same time: aborting the %s one ends only that", async (_which, aborted) => {
    const { sdk, spanExporter } = await setupBoth();
    const contexts: unknown[] = [];
    const { handler, call } = sharedLangchain(sdk, { onRead: () => contexts.push(getSessionId()) });
    const signals: AbortSignal[] = [];
    const controllers = [new AbortController(), new AbortController()];
    const streams: Stream[] = [];
    for (const [n, { signal }] of controllers.entries()) {
      signals.push(signal);
      streams.push(await runWithContext({ sessionId: `call ${n}` }, () => call(signal)));
    }
    expect((await (streams[0] as Reader).next()).value).toBe(events[0]);
    controllers[aborted]!.abort();
    expect(handler.openRuns).toBe(1);
    const goesOn = 1 - aborted;
    expect(await read(streams[goesOn]!)).toEqual(events.slice(1));
    // Nobody can tell whose read the first one was, so it ran in the newer call's context.
    expect([...new Set(contexts)]).toEqual([...new Set(["call 1", `call ${goesOn}`])]);
    const recorded = spanExporter.getFinishedSpans().map((span) => [span.attributes["gen_ai.conversation.id"], span.status.code]);
    expect(recorded).toEqual([[`call ${aborted}`, UNSET], [`call ${goesOn}`, OK]]);
    expect(signals.map((signal) => getEventListeners(signal, "abort").length)).toEqual([0, 0]);
  });

  it.each<[string, (calls: ReturnType<typeof sharedLangchain>) => unknown, SpanStatusCode]>([
    ["LangChain reports its end", ({ reportEnd }) => reportEnd(), OK],
    ["the app then calls return()", ({ stream }) => (stream as Reader).return!(), UNSET],
  ])("keep a run that is still open after the last read until %s", async (_when, end, status) => {
    const { sdk, spanExporter } = await setupBoth();
    const calls = sharedLangchain(sdk, {}, { ends: false });
    const controller = new AbortController();
    expect(await read(await calls.call(controller.signal))).toEqual(events);
    controller.abort();
    expect(calls.handler.openRuns).toBe(1);
    await end(calls);
    expect(calls.handler.openRuns).toBe(0);
    expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual([status]);
  });

  it("and one gets it while another is leaving it: only the older one ends", async () => {
    const { sdk, spanExporter } = await setupBoth();
    const contexts: unknown[] = [];
    let finish!: () => void;
    const finished = new Promise<void>((resolve) => (finish = resolve));
    const streamFrom = (generator: Reader) => {
      const end = generator.return!;
      generator.return = (value) => (end(value), finished as never);
      return ReusableStream.fromAsyncGenerator(generator);
    };
    const { handler, call } = sharedLangchain(sdk, { onRead: () => contexts.push(getSessionId()) }, { streamFrom });
    const { signal } = new AbortController();
    const older = (await runWithContext({ sessionId: "older" }, () => call(signal))) as Reader;
    await older.next();
    const leaving = older.return!();
    expect(getEventListeners(signal, "abort")).toEqual([]);
    const newer = await runWithContext({ sessionId: "newer" }, () => call());
    finish();
    await leaving;
    expect(handler.openRuns).toBe(1);
    expect(await read(newer)).toEqual(events);
    expect([...new Set(contexts)]).toEqual(["older", "newer"]);
    expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual([UNSET, OK]);
  });

  it("end their run if the app gets no stream", async () => {
    const { handler, call } = sharedLangchain((await setupBoth()).sdk, {}, { wrap: broken });
    await expect(call()).rejects.toThrow("broken");
    expect(handler.openRuns).toBe(0);
  });

  it("leave the stream alone if what opens it can't be replaced", async () => {
    const streamFrom = (generator: Reader) => locked({ next: broken, ...streamOver(() => generator) }, Symbol.asyncIterator);
    const { stream, call } = sharedLangchain((await setupBoth()).sdk, {}, { streamFrom });
    expect(await read(await call())).toEqual(events);
    expect(stream).toHaveProperty("next", broken);
  });

  it("leave the generator alone if they were aborted before the app got the stream", async () => {
    let generator!: Reader;
    const streamFrom = (source: Reader) => ReusableStream.fromAsyncGenerator((generator = source));
    const { call } = sharedLangchain((await setupBoth()).sdk, {}, { streamFrom });
    const { next } = generator;
    await call(AbortSignal.abort());
    expect(generator.next).toBe(next);
  });

  it.each(endings.flatMap((ending) => [{ ...ending, of: "model" }, { ...ending, of: "chain" }]))("of a $of don't show the app an error in Struct's own cleanup when it $how", async ({ of, ...ending }) => {
    const { handler, stream, generator, call } = sharedLangchain((await setupBoth()).sdk, { fails: ending.fails }, { chain: of === "chain" });
    const signal = { aborted: false, addEventListener: () => undefined, removeEventListener: broken };
    expect(await read(await call(signal), ending)).toEqual(expected(ending));
    expect(handler.openRuns).toBe(0);
    expect(left([stream, generator])).toBe(0);
  });
});

/** `answer` in an object that isn't a promise. Node doesn't report an error in it that nobody awaits. */
const unlikeAPromise = (answer: Promise<unknown>) => (answer.catch(() => undefined), onlyOnce((...uses) => void answer.then(...uses)));

describe.each<[string, (answer: Promise<unknown>) => unknown, (answer: any) => unknown]>([
  ["its generator's answer, which isn't a promise", unlikeAPromise, (answer) => answer],
  ["its generator's answer, which isn't a promise, in a promise", unlikeAPromise, (answer) => Promise.resolve(answer)],
  ["its generator's promise", (answer) => answer, (answer) => answer],
])("a LangChain stream that hands on %s", (_what, gives, handOn) => {
  it.each<[string, (stream: Stream) => Promise<unknown>]>([
    ["awaits", async (stream) => (await read(stream)).map((got) => (got === lost ? "that very error" : got))],
    ["never awaits", async (stream) => void (await readOne(stream)).next()],
  ])("ends as without Struct when the app %s an error in it", async (_how, use) => {
    const streamFrom = (generator: Reader) => {
      const { next } = generator;
      generator.next = () => gives(next()) as never;
      return Object.assign(ReusableStream.fromAsyncGenerator(generator), { next: () => handOn(generator.next()) });
    };
    const outcome = async (stream: Stream) => {
      let got: unknown;
      const unhandled = await unhandledIn(async () => void (got = await use(stream)));
      return { got, unhandled };
    };
    const withoutStruct = await outcome(streamFrom(newReader({ fails: true })));
    const { sdk, spanExporter } = await setupBoth();
    const { handler, stream, generator, call } = sharedLangchain(sdk, { fails: true }, { streamFrom });
    asked = [];
    expect(await outcome(await call())).toEqual(withoutStruct);
    expect(asked).toEqual(asked.map(() => ({ lookUps: 1, calls: 1 })));
    expect(spanExporter.getFinishedSpans().map((span) => span.status.code)).toEqual([SpanStatusCode.ERROR]);
    expect(handler.openRuns).toBe(0);
    expect(left([stream, generator])).toBe(0);
  });
});

it.each<[string, (reader: Reader) => Stream]>([
  ["is its own reader", (reader) => reader],
  ["has a separate reader", (reader) => streamOver(() => reader)],
  ["is a reader, and has a separate one", (reader) => ({ next: newReader().next, ...streamOver(() => reader) })],
  ["is a reader whose throw() can't be replaced, and has a separate one", (reader) => locked({ ...newReader(), ...streamOver(() => reader) }, "throw")],
  ["is its own reader, with a record whose Set is broken", (reader) => Object.assign(reader, { next: forged(reader.next, { calls: brokenSet() }) })],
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
  expect(offers(stream)).toEqual(offers(streamFrom(newReader())));
  const opened = stream[Symbol.asyncIterator]() as Reader;
  expect([(await opened.next()).value, ...(await read(opened))]).toEqual(events);
  expect(await opened.return!("sent")).toEqual({ value: "sent" });
  expect(new Set(contexts.map(String))).toEqual(new Set(["the call,true"]));
});
