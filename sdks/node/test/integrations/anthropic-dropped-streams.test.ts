/**
 * An app can stop reading an answer from Claude without telling anyone. The visitor has left halfway, say.
 * Nobody reports the end of such a call, so Struct ends it once Node has cleared the stream and its readers.
 * The cases run on the oldest and newest supported release of Anthropic's package.
 */
import { once } from "node:events";
import { createServer, type Server } from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import { Readable, Writable } from "node:stream";
import { setTimeout as wait } from "node:timers/promises";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { SpanStatusCode } from "@opentelemetry/api";
import { hrTimeToMilliseconds } from "@opentelemetry/core";
import { BasicTracerProvider, type ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { patchCopy, wrapCreate } from "../../src/integrations/anthropic.js";
import { createTestHarness, findLogs, getLogBody, toolCallIds } from "../helpers/span-assertions.js";

type Reader = AsyncIterableIterator<any>;
type Stream = AsyncIterable<any> & { controller: AbortController; tee(): [Stream, Stream]; toReadableStream(): ReadableStream };

const load = createRequire(import.meta.url);
const { OK, UNSET } = SpanStatusCode;
setFlagsFromString("--expose-gc");
const collectGarbage = runInNewContext("gc") as () => void;

const answer = "an answer ".repeat(6);
const message = { id: "msg_1", model: "claude-x-1", content: [], usage: { input_tokens: 7, output_tokens: 1 } };
const events = (content: object[], stop_reason: string) => [
  { type: "message_start", message },
  ...content,
  { type: "message_delta", delta: { stop_reason }, usage: { output_tokens: 30 } },
  { type: "message_stop" },
];
const block = (content_block: object, deltas: object[]) => [
  { type: "content_block_start", index: 0, content_block },
  ...deltas.map((delta) => ({ type: "content_block_delta", index: 0, delta })),
  { type: "content_block_stop", index: 0 },
];
const text = block({ type: "text", text: "" }, [...answer].map((letter) => ({ type: "text_delta", text: letter })));
const search = (id: string) => block({ type: "tool_use", id, name: "search", input: {} }, [{ type: "input_json_delta", partial_json: "{}" }]);

/** What Claude answers, by the question. */
const answers: Record<string, object[]> = {
  hi: events(text, "end_turn"),
  "search, then talk": events([...search("toolu_first"), ...text], "tool_use"),
  "search again": events(search("toolu_second"), "tool_use"),
  declined: events([...block({ type: "fallback", to: { model: "claude-y" } }, []), ...text], "end_turn"),
};

let server: Server;
let baseURL: string;

/** The answer starts after 30 ms. Its first three events come 30 ms apart, and the others 1 ms. */
beforeAll(async () => {
  server = createServer(async (request, response) => {
    const { messages } = (await new Response(Readable.toWeb(request) as ReadableStream).json()) as { messages: { content: string }[] };
    await wait(30);
    response.writeHead(200, { "content-type": "text/event-stream" }).flushHeaders();
    for (const [n, event] of answers[messages[0]!.content]!.entries()) {
      await wait(n < 3 ? 30 : 1);
      response.write(`event: ${(event as { type: string }).type}\ndata: ${JSON.stringify(event)}\n\n`);
    }
    response.end();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  baseURL = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

afterAll(() => new Promise((resolve) => server.close(resolve)));

type Release = { library: string; api?: "messages" | "beta"; options?: object };
const oldest: Release = { library: "@anthropic-ai/sdk" };
const newest: Release = { library: "anthropic-v1" };

/** Struct is on, and the app has a client of that release. */
function setUp({ library, api = "messages", options }: Release = newest, contentCapture?: ContentCaptureMode) {
  const { sdk, spanExporter, logExporter } = createTestHarness({ contentCapture });
  const { Anthropic } = load(library);
  patchCopy(sdk, load(library));
  const client = new Anthropic({ apiKey: "offline-test-key", baseURL, maxRetries: 0, ...options });
  const messages = api === "beta" ? client.beta.messages : client.messages;
  const ask = (question = "hi", request?: object): Promise<Stream> =>
    messages.create({ model: "claude-x", max_tokens: 16, messages: [{ role: "user", content: question }], stream: true }, request);
  const spans = () => spanExporter.getFinishedSpans().filter((span) => span.name.startsWith("chat"));
  const recorded = () => spans().map(({ status, attributes }) => [status.code, attributes["gen_ai.usage.input_tokens"], attributes["gen_ai.usage.output_tokens"]]);
  /** Clears memory until `done` no longer fails. */
  const clearing = (done: () => void) => vi.waitFor(() => (collectGarbage(), done()));
  const cleared = (count = 1) => clearing(() => expect(spans()).toHaveLength(count));
  return { sdk, spanExporter, logExporter, ask, spans, recorded, clearing, cleared };
}

const never = () => new Promise<never>(() => undefined);
const lasted = (span: ReadableSpan) => hrTimeToMilliseconds(span.endTime) - hrTimeToMilliseconds(span.startTime);
const byHand = (stream: Stream) => stream[Symbol.asyncIterator]() as Reader;
const readThree = async (reader: { next(): Promise<any> }) => {
  for (let n = 0; n < 3; n++) await reader.next();
};
/** The answer's text, read with a pause of `pause` ms after each event. */
const read = async (stream: AsyncIterable<any>, pause = 0) => {
  let got = "";
  for await (const event of stream) (got += event.delta?.text ?? ""), await wait(pause);
  return got;
};
/** What `app` answers while Node clears memory again and again. */
const whileClearing = async <T>(app: () => Promise<T>) => {
  const clearing = setInterval(collectGarbage, 40);
  return app().finally(() => clearInterval(clearing));
};

describe.each<[string, Release]>([
  ["0.30", oldest],
  ["1.25", newest],
])("@anthropic-ai/sdk %s: a call", (_release, release) => {
  it.each<[string, (stream: Stream) => unknown]>([
    ["stops reading it by hand", (stream) => readThree(byHand(stream))],
    ["stops reading it through getReader()", async (stream) => {
      const reader = stream.toReadableStream().getReader();
      await readThree({ next: () => reader.read() });
    }],
    ["waits in its loop for a visitor who has left", async (stream) => {
      let got = 0;
      void (async () => { for await (const _ of stream) if (++got === 3) await never(); })();
      await vi.waitFor(() => expect(got).toBe(3));
    }],
    ["pipes it into a response that closes", async (stream) => {
      let got = 0;
      const response = new Writable({ objectMode: true, write: (_event, _encoding, next) => void (++got === 3 ? response.destroy() : next()) });
      Readable.from(stream).pipe(response);
      await once(response, "close");
    }],
    ["answers with a ReadableStream that has no cancel(), and the visitor leaves", async (stream) => {
      const reader = byHand(stream);
      const visitor = new ReadableStream({ pull: async (body) => body.enqueue((await reader.next()).value) }, { highWaterMark: 0 }).getReader();
      await readThree({ next: () => visitor.read() });
      await visitor.cancel();
    }],
    ["splits it with tee() and leaves both loops", async (stream) => {
      for (const half of stream.tee()) {
        let got = 0;
        for await (const _ of half) if (++got === 3) break;
      }
    }],
  ])("ends at its last piece if the app %s", async (_how, drop) => {
    const { ask, spans, recorded, cleared } = setUp(release);
    await (async () => drop(await ask()))();
    const dropped = Date.now();
    await wait(150);
    expect(spans()).toEqual([]);

    await cleared();

    expect(recorded()).toEqual([[UNSET, 7, 1]]);
    expect(lasted(spans()[0]!)).toBeGreaterThan(100);
    expect(hrTimeToMilliseconds(spans()[0]!.endTime)).toBeLessThan(dropped + 100);
    expect(spans()[0]!.attributes).toMatchObject({ "gen_ai.response.id": "msg_1", "gen_ai.response.model": "claude-x-1" });
  });

  it("ends when the answer started if the app never reads it", async () => {
    const { ask, spans, recorded, cleared } = setUp(release);
    await ask();
    const dropped = Date.now();
    await wait(150);
    await cleared();
    expect(recorded()).toEqual([[UNSET, undefined, undefined]]);
    expect(lasted(spans()[0]!)).toBeGreaterThan(20);
    expect(hrTimeToMilliseconds(spans()[0]!.endTime)).toBeLessThan(dropped + 100);
  });

  it("names the model that took over from the one that declined", async () => {
    const { ask, spans, cleared } = setUp(release);
    await (async () => readThree(byHand(await ask("declined"))))();
    await cleared();
    expect(spans()[0]!.attributes["gen_ai.response.model"]).toBe("claude-y");
  });

  it.each<[string, (asked: Promise<Stream>) => Promise<string>]>([
    ["reads it slowly", async (asked) => read(await asked, 3)],
    ["has only the stream for now", async (asked) => { const stream = await asked; await wait(200); return read(stream); }],
    ["has only the promise for now", async (asked) => { await wait(200); return read(await asked); }],
    ["has only the reader", async (asked) => { const reader = byHand(await asked); await wait(200); return read(reader, 1); }],
    ["has only the reader's functions", async (asked) => { const reader = { ...byHand(await asked) }; await wait(200); return read(reader, 1); }],
    ["reads one half of it", async (asked) => { const half = (await asked).tee()[1]; await wait(200); return read(half, 1); }],
    ["reads it as a ReadableStream", async (asked) => {
      const lines = (await asked).toReadableStream().pipeThrough(new TextDecoderStream() as never) as ReadableStream<string>;
      await wait(200);
      const got: string[] = [];
      for await (const line of lines as never as AsyncIterable<string>) got.push(line), await wait(1);
      return read(Readable.from(got.join("").trim().split("\n").map((line) => JSON.parse(line))));
    }],
  ])("isn't ended while the app %s", async (_how, use) => {
    const { ask, recorded, cleared } = setUp(release);
    expect(await whileClearing(() => use(ask()))).toBe(answer);
    await cleared();
    expect(recorded()).toEqual([[OK, 7, 30]]);
  });

  it("ends with its last event, even if the app doesn't read on to the end", async () => {
    const { ask, recorded } = setUp(release);
    const stream = await ask();
    const reader = byHand(stream);
    while ((await reader.next()).value.type !== "message_stop") expect(recorded()).toEqual([]);
    expect(recorded()).toEqual([[OK, 7, 30]]);
    stream.controller.abort();
    await reader.next();
    expect(recorded()).toEqual([[OK, 7, 30]]);
  });

  it("is recorded once, also when Node clears it after its end", async () => {
    const { logExporter, ask, recorded, clearing } = setUp(release, ContentCaptureMode.SpanAndEvent);
    let gone!: WeakRef<object>;
    await (async () => {
      const stream = await ask();
      gone = new WeakRef(stream);
      expect(await read(stream)).toBe(answer);
    })();
    await clearing(() => expect(gone.deref() === undefined).toBe(true));
    await wait(20);
    expect(recorded()).toEqual([[OK, 7, 30]]);
    expect(findLogs(logExporter, "gen_ai.choice")).toHaveLength(1);
  });

  it("isn't kept once it has ended, if the app keeps its abort signal", async () => {
    const { ask, recorded, clearing, cleared } = setUp(release);
    const { signal } = new AbortController();
    let headers!: WeakRef<object>;
    await (async () => {
      const request = { signal, headers: { "x-visitor": "1" } };
      headers = new WeakRef(request.headers);
      await readThree(byHand(await ask("hi", request)));
    })();
    await cleared();
    await clearing(() => expect(headers.deref() === undefined).toBe(true));
    expect(recorded()).toEqual([[UNSET, 7, 1]]);
    expect(signal.aborted).toBe(false);
  });

  // Anthropic's newer packages keep such a stream themselves.
  it.runIf(release === oldest)("ends if only its own abort signal knows the stream", async () => {
    const { ask, recorded, cleared } = setUp(release);
    await (async () => {
      const { signal } = new AbortController();
      const stream = await ask("hi", { signal });
      signal.addEventListener("abort", () => stream.controller.abort());
      await readThree(byHand(stream));
    })();
    await cleared();
    expect(recorded()).toEqual([[UNSET, 7, 1]]);
  });

  it("shows the answer up to there, at that time and in its own conversation", async () => {
    const { sdk, logExporter, ask, spans, cleared } = setUp(release, ContentCaptureMode.SpanAndEvent);
    await sdk.agent({ name: "shop", sessionId: "the visitor" }, async () => readThree(byHand(await ask())));
    await wait(150);
    await cleared();
    const [span] = spans();
    expect(span!.attributes["gen_ai.output.messages"]).toContain('"content":"a"');
    const [choice] = findLogs(logExporter, "gen_ai.choice");
    expect(getLogBody(choice!)).toContain('"content":"a"');
    expect(choice!.spanContext?.spanId).toBe(span!.spanContext().spanId);
    expect(choice!.attributes["gen_ai.conversation.id"]).toBe("the visitor");
    expect(Math.abs(hrTimeToMilliseconds(choice!.hrTime) - hrTimeToMilliseconds(span!.endTime))).toBeLessThan(20);
  });

  it("gives its tool's ID to no later tool", async () => {
    const { sdk, spanExporter, ask, cleared } = setUp(release);
    await sdk.agent({ name: "shop" }, async () => {
      await (async () => {
        const reader = byHand(await ask("search, then talk"));
        while ((await reader.next()).value.type !== "content_block_stop");
      })();
      await cleared();
      await read(await ask("search again"));
      await sdk.tool({ name: "search" }, async () => "found");
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_second"]);
  });
});

it.each<[string, Release]>([
  ["beta.messages", { ...newest, api: "beta" }],
  ["the package's own tracing on", { ...newest, options: { openTelemetry: { tracerProvider: new BasicTracerProvider() } } }],
])("with %s, a call ends once the app drops it, and not before", async (_what, release) => {
  const { ask, recorded, cleared } = setUp(release);
  expect(await whileClearing(async () => { const reader = byHand(await ask()); await wait(200); return read(reader); })).toBe(answer);
  await (async () => readThree(byHand(await ask())))();
  await cleared(2);
  expect(recorded()).toEqual([[OK, 7, 30], [UNSET, 7, 1]]);
});

describe("a package's own kind of stream", () => {
  async function* reads() {
    for (const event of answers.hi!) yield (await wait(1), event);
  }
  const streamOver = (open: () => object) => ({ controller: new AbortController(), [Symbol.asyncIterator]: open }) as unknown as Stream;
  /** Struct's `messages.create()` over a package whose own one gives `stream()`. */
  const askFor = (stream: () => Stream) => {
    const create = wrapCreate((async () => stream()) as never) as (params: object) => Promise<Stream>;
    return () => create({ model: "claude-x", stream: true });
  };

  it("may serve two calls: neither ends while the app can read it", async () => {
    const { recorded, cleared } = setUp();
    await (async () => {
      let reader = reads();
      const shared = streamOver(() => reader);
      const ask = askFor(() => shared);
      await ask();
      expect(await whileClearing(async () => { const opened = byHand(await ask()); await wait(100); return read(opened); })).toBe(answer);
      expect(recorded()).toEqual([[OK, 7, 30], [OK, 7, 30]]);
      reader = reads();
      await ask();
      await readThree(byHand(await ask()));
    })();
    await cleared(4);
    expect(recorded().slice(2)).toEqual([[UNSET, 7, 1], [UNSET, 7, 1]]);
  });

  it("may give another reader for the rest: the call goes on while the app has that one", async () => {
    const { recorded } = setUp();
    const ask = askFor(() => streamOver(() => {
      const generator = reads();
      const next = () => generator.next();
      return { next, [Symbol.asyncIterator]: () => ({ next, [Symbol.asyncIterator]() { return this; } }) };
    }));
    const opened = await (async () => byHand(await ask())[Symbol.asyncIterator]())();
    expect(await whileClearing(async () => { await wait(100); return read(opened); })).toBe(answer);
    expect(recorded()).toEqual([[OK, 7, 30]]);
  });

  it.each<[string, () => Stream]>([
    ["be split in a way of its own", () => {
      const source = Readable.toWeb(Readable.from(reads())) as ReadableStream;
      return Object.assign(streamOver(() => source[Symbol.asyncIterator]()), { tee: () => source.tee() as never });
    }],
    ["open its readers in two ways", () => {
      const open = function (this: any) { return this.saved ?? this.iterator(); };
      return Object.assign(streamOver(open), { saved: reads(), iterator: reads });
    }],
  ])("may %s: the app reads it as ever", async (_how, make) => {
    const { recorded } = setUp();
    expect(await read(await askFor(make)())).toBe(answer);
    expect(recorded()).toEqual([[OK, 7, 30]]);
  });

  it("a fault while a dropped call ends reaches nobody", async () => {
    const { sdk, recorded, cleared } = setUp(newest, ContentCaptureMode.SpanAndEvent);
    const broken = () => { throw new Error("broken"); };
    sdk.addLogRecordProcessor({ onEmit: broken, forceFlush: async () => undefined, shutdown: async () => undefined });
    sdk.addSpanProcessor({ onStart: () => undefined, onEnd: broken, forceFlush: async () => undefined, shutdown: async () => undefined });
    const { signal } = new AbortController();
    signal.removeEventListener = broken;
    const ask = askFor(() => Object.assign(streamOver(reads), { controller: { signal } }));
    await (async () => readThree(byHand(await ask())))();
    await cleared();
    await wait(20);
    expect(recorded()).toEqual([[UNSET, 7, 1]]);
  });
});
