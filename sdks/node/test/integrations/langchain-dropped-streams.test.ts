/**
 * An app can stop reading a LangChain stream without telling it. Its loop waits for a visitor who has
 * left, say. LangChain never reports the end of such a call, so Struct ends it once Node has cleared
 * LangChain's own object for it. The cases run on the oldest and newest supported release.
 */
import { once } from "node:events";
import { createRequire } from "node:module";
import { Readable, Writable } from "node:stream";
import { setTimeout as wait } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { SpanStatusCode } from "@opentelemetry/api";
import { hrTimeToMilliseconds } from "@opentelemetry/core";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { describe, expect, it, vi } from "vitest";

import * as langchain from "../../src/integrations/langchain.js";
import { setupLangChainOnly } from "../helpers/e2e-setup.js";

type Stream = ReadableStream<any> & AsyncIterableIterator<any>;

const load = createRequire(import.meta.url);
const { OK, UNSET } = SpanStatusCode;
setFlagsFromString("--expose-gc");
const collectGarbage = runInNewContext("gc") as () => void;

/** Struct is on, and LangChain's `library` is patched. */
async function setUp(library: string) {
  const { sdk, spanExporter } = await setupLangChainOnly();
  langchain.patchCallbacksCopy(sdk, load(`${library}/callbacks/manager`));
  langchain.patchChatModelsCopy(sdk, load(`${library}/language_models/chat_models`));
  langchain.patchStreamCopy(sdk, load(`${library}/utils/stream`));
  langchain.patchRunnablesCopy(sdk, load(`${library}/runnables`));
  const handler = langchain.getLangchainHandler()!;
  /** In the order of their names. Node clears a chain and its model in any order. */
  const spans = () => spanExporter.getFinishedSpans().sort((one, other) => (one.name < other.name ? -1 : 1));
  const recorded = () => spans().map((span) => [span.name, span.status.code]);
  const noneOpen = () => vi.waitFor(() => (collectGarbage(), expect(handler.openRuns).toBe(0)));
  return { handler, spans, recorded, noneOpen };
}

const answer = "an answer";
/** Each letter of the answer takes 10 ms. */
const model = (library: string, fields = {}) =>
  new (load(`${library}/utils/testing`).FakeListChatModel)({ responses: [answer], sleep: 10, ...fields });
const chain = (library: string) =>
  load(`${library}/runnables`).RunnableLambda.from((question: string) => question).pipe(model(library)).withConfig({ runName: "shop" });

const never = () => new Promise<never>(() => undefined);
const lasted = (span: ReadableSpan) => hrTimeToMilliseconds(span.endTime) - hrTimeToMilliseconds(span.startTime);

/** Ways to stop reading without telling the stream, and how many pieces the app has got by then. */
const drops: [string, number, (stream: Stream) => unknown][] = [
  ["never reads it", 1, () => undefined],
  ["stops reading it by hand", 3, async (stream) => { for (let n = 0; n < 3; n++) await stream.next(); }],
  ["stops reading it through getReader()", 3, async (stream) => { const reader = stream.getReader(); for (let n = 0; n < 3; n++) await reader.read(); }],
  ["waits in its loop for a visitor who has left", 3, async (stream) => {
    let got = 0;
    void (async () => { for await (const _ of stream) if (++got === 3) await never(); })();
    await vi.waitFor(() => expect(got).toBe(3));
  }],
  ["pipes it into a response that closes", 3, async (stream) => {
    let got = 0;
    const response = new Writable({ objectMode: true, write: (_piece, _encoding, next) => void (++got === 3 ? response.destroy() : next()) });
    Readable.from(stream).pipe(response);
    await once(response, "close");
  }],
  ["answers with a ReadableStream that has no cancel(), and the visitor leaves", 3, async (stream) => {
    const visitor = new ReadableStream({ pull: async (body) => body.enqueue((await stream.next()).value) }, { highWaterMark: 0 }).getReader();
    for (let n = 0; n < 3; n++) await visitor.read();
    await visitor.cancel();
  }],
];

describe.each(["langchain-core-v0", "@langchain/core"])("%s", (library) => {
  describe.each([
    ["a model's stream", model, ["chat unknown"]],
    ["a chain's stream", chain, ["chat unknown", "invoke_agent shop"]],
  ])("%s", (_kind, make, names) => {
    it.each(drops)("ends at its last piece if the app %s", async (_how, pieces, drop) => {
      const { handler, spans, recorded, noneOpen } = await setUp(library);
      await (async () => drop(await make(library).stream("hi")))();
      const dropped = Date.now();
      expect(handler.openRuns).toBeGreaterThan(0);
      await wait(150);

      await noneOpen();

      expect(recorded()).toEqual(names.map((name) => [name, UNSET]));
      for (const span of spans()) {
        expect(lasted(span)).toBeGreaterThan(pieces * 9);
        expect(hrTimeToMilliseconds(span.endTime)).toBeLessThan(dropped + 100);
      }
      const [chat, shop] = spans();
      if (shop) expect(chat!.parentSpanContext?.spanId).toBe(shop.spanContext().spanId);
    });
  });

  const { CallbackManager } = load(`${library}/callbacks/manager`);
  const { FakeLLM, FakeListChatModel, FakeRetriever } = load(`${library}/utils/testing`);
  const { Runnable, RunnableLambda } = load(`${library}/runnables`);
  const { DynamicTool } = load(`${library}/tools`);

  it.each<[string, () => Promise<unknown>]>([
    ["chat unknown", () => Object.assign(new FakeLLM({}), { _call: never }).invoke("hi")],
    ["chat unknown", () => Object.assign(new FakeListChatModel({ responses: [] }), { _generate: never }).invoke("hi")],
    ["invoke_agent shop", () => RunnableLambda.from(never).withConfig({ runName: "shop" }).invoke("hi")],
    ["execute_tool search", () => new DynamicTool({ name: "search", description: "Searches", func: never }).invoke("hi")],
    ["retrieval FakeRetriever", () => Object.assign(new FakeRetriever(), { _getRelevantDocuments: never }).invoke("hi")],
  ])("%s ends if nothing can finish it any more", async (name, start) => {
    const { handler, recorded, noneOpen } = await setUp(library);
    void start();
    await wait(20);
    expect(handler.openRuns).toBe(1);
    await noneOpen();
    expect(recorded()).toEqual([[name, UNSET]]);
  });

  it("a chain lasts until the last call that is part of it has ended", async () => {
    const { spans, recorded, noneOpen } = await setUp(library);
    const asks = async (question: string, config: object) => (await model(library, { sleep: 100 }).invoke(question, config), never());
    void RunnableLambda.from(asks).withConfig({ runName: "shop" }).invoke("hi");
    await wait(150);
    await noneOpen();
    expect(recorded()).toEqual([["chat unknown", OK], ["invoke_agent shop", UNSET]]);
    expect(lasted(spans()[1]!)).toBeGreaterThan(90);
  });

  it("a finished call isn't kept, even if the app keeps LangChain's object for it", async () => {
    const { handler } = await setUp(library);
    const objects: { runId: string }[] = [];
    let run!: WeakRef<object>;
    const _generate = async (_messages: unknown, _options: unknown, object: { runId: string }) => {
      objects.push(object);
      run = new WeakRef((handler as unknown as { runs: Map<string, object> }).runs.get(object.runId)!);
      return { generations: [] };
    };
    await Object.assign(model(library), { _generate }).generate([[]]);
    await vi.waitFor(() => (collectGarbage(), expect(run.deref() === undefined).toBe(true)));
    expect(objects).toHaveLength(1);
  });

  const read = async (stream: Stream, pause = 0) => {
    let text = "";
    for await (const piece of stream) (text += piece.content), await wait(pause);
    return text;
  };
  const slowly = async () => (await wait(200), answer);

  it.each<[string, string[], () => Promise<unknown>]>([
    ["a stream the app reads slowly", ["chat unknown"], async () => read(await model(library).stream("hi"), 30)],
    ["a stream the app reads later", ["chat unknown"], async () => { const stream = await model(library).stream("hi"); await wait(200); return read(stream); }],
    ["a chain's stream the app reads slowly", ["chat unknown", "invoke_agent shop"], async () => read(await chain(library).stream("hi"), 30)],
    ["a slow answer", ["chat unknown"], async () => (await model(library, { sleep: 200 }).invoke("hi")).content],
    ["a slow answer the app doesn't wait for", ["chat unknown"], async () => { void model(library, { sleep: 200 }).invoke("hi"); return slowly(); }],
    ["a slow tool", ["execute_tool search"], () => new DynamicTool({ name: "search", description: "Searches", func: slowly }).invoke("hi")],
  ])("%s isn't ended, however often Node clears memory", async (_call, names, use) => {
    const { handler, recorded } = await setUp(library);
    const collecting = setInterval(collectGarbage, 10);
    try {
      expect(await use()).toBe(answer);
      await vi.waitFor(() => expect(handler.openRuns).toBe(0));
    } finally {
      clearInterval(collecting);
    }
    collectGarbage();
    await wait(20);
    expect(recorded()).toEqual(names.map((name) => [name, OK]));
  });

  it("a dropped call doesn't end a later one with the same run id", async () => {
    const { recorded, noneOpen } = await setUp(library);
    const runId = "11111111-1111-4111-8111-111111111111";
    await (async () => (await model(library).stream("hi", { runId })).next())();
    const later = await model(library).stream("hi", { runId });
    for (let n = 0; n < 5; n++) collectGarbage(), await wait(10);
    expect(await read(later)).toBe(answer);
    await noneOpen();
    expect(recorded()).toEqual([["chat unknown", OK]]);
  });

  it("a call the app leaves early ends, even if Struct can't see that", async () => {
    await langchain.unpatch();
    const { stream } = Runnable.prototype;
    // An app's own version, which was there before Struct. Struct sees only the object it returns.
    Runnable.prototype.stream = async function (...args: unknown[]) {
      const inner = await stream.apply(this, args);
      return { next: () => inner.next(), return: () => inner.return(), [Symbol.asyncIterator]() { return this; } };
    };
    try {
      const { recorded, noneOpen } = await setUp(library);
      await (async () => { for await (const _ of await model(library).stream("hi")) break; })();
      await noneOpen();
      expect(recorded()).toEqual([["chat unknown", UNSET]]);
    } finally {
      await langchain.unpatch();
      Runnable.prototype.stream = stream;
    }
  });

  it("LangChain gets its own functions back when Struct is switched off", async () => {
    const starts = () => ["handleLLMStart", "handleChatModelStart", "handleChainStart", "handleToolStart", "handleRetrieverStart"].map((name) => CallbackManager.prototype[name]);
    await langchain.unpatch();
    const own = starts();
    await setUp(library);
    for (const [n, start] of starts().entries()) expect(start).not.toBe(own[n]);
    await langchain.unpatch();
    expect(starts()).toEqual(own);
  });
});
