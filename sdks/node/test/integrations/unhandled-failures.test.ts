/**
 * Node reports a failed model call that nobody handles, and by default that stops the app. Struct
 * watches the same call, which hides the failure from Node, so Struct must warn about it. It must
 * not warn about a failure that the app handles.
 *
 * Runs the oldest and newest supported release of each package against a real HTTP server.
 */
import { once } from "node:events";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { setTimeout as wait } from "node:timers/promises";

import { SpanStatusCode } from "@opentelemetry/api";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import { defaultInternalLogger } from "../../src/core.js";
import { getGlobalState } from "../../src/global-state.js";
import * as anthropic from "../../src/integrations/anthropic.js";
import * as openai from "../../src/integrations/openai.js";
import { observeAnswer } from "../../src/observe-answer.js";
import { createTestHarness, findSpans, type TestHarness } from "../helpers/span-assertions.js";

type Client = any;
type Case = [how: string, run: (client: Client) => unknown];
type Missed = [how: string, warning: string, run: (client: Client) => unknown];
/** Makes a call that fails, and returns what the app does with it later. */
type Late = [what: string, warning: string, start: (client: Client) => () => Promise<unknown>];

const CATCH = "Add a catch() to the call, or wait for calls that run at the same time with Promise.all().";
const LISTEN = 'Add "error" and "abort" listeners to the stream.';
const REFUSED = "BadRequestError, HTTP 400";
const warning = (call: string, failure: string, advice = CATCH) =>
  `[struct-sdk] ${call} failed (${failure}), and nothing was handling the failure when it happened. ` +
  `A later version of Struct will pass such failures on to Node, which by default stops the app. ${advice} ` +
  "Struct prints this once for each kind of call.";

const ask = { max_tokens: 9, messages: [{ role: "user", content: "hi" }] };
const format = { type: "json_schema", name: "p", strict: true, schema: { type: "object" } };
const drain = async (stream: AsyncIterable<unknown>) => { for await (const _ of stream); };
const stream = (client: Client, model = "refused") => client.messages.stream({ model, ...ask });
const abortStream = async (client: Client, use: (answer: any) => unknown = () => {}) => {
  const answer = stream(client, "held");
  use(answer);
  await wait(20);
  answer.abort();
};
const parse = (client: Client) => client.responses.parse({ model: "refused", input: "hi", text: { format } });

const CREATE = "Anthropic's messages.create()";
const STREAM = "Anthropic's messages.stream()";
const RESPOND = "OpenAI's responses.create()";
const PARSE = "OpenAI's responses.parse()";
const anthropicCalls = (brokenOff: string, handled: Case[] = []) => ({
  patch: anthropic.patchCopy,
  name: CREATE,
  create: (client: Client, model = "refused", options = {}) => client.messages.create({ model, ...ask }, options),
  missed: [
    ["streams it", warning(CREATE, REFUSED), (client) => void client.messages.create({ model: "refused", stream: true, ...ask })],
    ["only listens for its text", warning(STREAM, REFUSED, LISTEN), (client) => void stream(client).on("text", () => undefined)],
    ["only listens for its text, and it breaks off", warning(STREAM, brokenOff, LISTEN), (client) => void stream(client, "breaks").on("text", () => undefined)],
    ["aborts its stream", warning(STREAM, "APIUserAbortError", LISTEN), (client) => abortStream(client)],
    ["aborts a stream that it only listens to for errors", warning(STREAM, "APIUserAbortError", LISTEN), (client) => abortStream(client, (answer) => answer.on("error", () => undefined))],
  ] as Missed[],
  late: [["a stream", warning(STREAM, REFUSED, LISTEN), (client) => {
    const answer = stream(client);
    return () => answer.finalMessage();
  }]] as Late[],
  handled: [
    ["listens for its error", (client) => void stream(client).on("error", () => undefined)],
    ["listens for its error once", (client) => void stream(client).once("error", () => undefined)],
    ["listens for its abort", (client) => abortStream(client, (answer) => answer.on("abort", () => undefined))],
    ["waits for its text, and aborts it", (client) => abortStream(client, (answer) => answer.emitted("text"))],
    ["awaits its last message", (client) => stream(client).finalMessage().catch(() => undefined)],
    ["awaits its last message, and aborts it", (client) => abortStream(client, (answer) => answer.finalMessage().catch(() => undefined))],
    ["loops over its stream", (client) => drain(stream(client)).catch(() => undefined)],
    ["loops over its stream, and it breaks off", (client) => drain(stream(client, "breaks")).catch(() => undefined)],
    ...handled,
  ] as Case[],
});
const openaiCalls = {
  patch: openai.patchCopy,
  name: RESPOND,
  create: (client: Client, model = "refused", options = {}) => client.responses.create({ model, input: "hi" }, options),
  missed: [["parses it", warning(PARSE, REFUSED), (client) => void parse(client)]] as Missed[],
  late: [["a parsed call", warning(PARSE, REFUSED), (client) => {
    const call = parse(client);
    return () => call;
  }]] as Late[],
  handled: [
    ["awaits the parsed answer", (client) => parse(client).catch(() => undefined)],
    ["parses the raw response", (client) => parse(client).asResponse().catch(() => undefined)],
  ] as Case[],
};

const vitest = process.listeners("unhandledRejection");
let reported: string[] = [];
const onReported = (error: unknown) => void reported.push((error as Error).constructor.name);
const console_ = vi.spyOn(console, "warn");
/** What Struct printed about calls that failed. */
const warned = () => console_.mock.calls.map(([line]) => String(line)).filter((line) => line.includes("handling the failure"));
const kindOf = (line: string) => line.split(" failed")[0];
beforeEach(() => {
  reported = [];
  console_.mockReset().mockImplementation(() => undefined);
  getGlobalState().unhandledCallsLogged?.clear();
  process.removeAllListeners("unhandledRejection").on("unhandledRejection", onReported);
});
afterEach(() => {
  process.off("unhandledRejection", onReported);
  for (const listener of vitest) process.on("unhandledRejection", listener);
});
afterAll(() => console_.mockRestore());

describe.each([
  { release: "@anthropic-ai/sdk 0.30", load: () => import("@anthropic-ai/sdk"), ...anthropicCalls("AnthropicError") },
  { release: "@anthropic-ai/sdk 1.25", load: () => import("anthropic-v1" as string), ...anthropicCalls("APIConnectionError", [
    ["awaits the response of a stream, and aborts it", (client) => abortStream(client, (answer) => answer.withResponse().catch(() => undefined))],
  ]) },
  { release: "openai 4.87", load: () => import("openai-v4" as string), ...openaiCalls },
  { release: "openai 7.82", load: () => import("openai-v7" as string), ...openaiCalls },
])("a failed call with $release", ({ load, patch, name, create, missed, late, handled }) => {
  let server: Server;
  let harness: TestHarness;
  let client: Client;
  const settled = async (calls = 1) => {
    await expect.poll(() => findSpans(harness.spanExporter, "chat ").length).toBe(calls);
    await wait(40);
    for (const span of findSpans(harness.spanExporter, "chat ")) expect(span.status.code).toBe(SpanStatusCode.ERROR);
  };

  beforeAll(async () => {
    server = createServer(async (req, res) => {
      let sent = "";
      for await (const chunk of req) sent += chunk;
      const { model } = JSON.parse(sent);
      if (model === "refused") {
        res.writeHead(400, { "content-type": "application/json", "x-should-retry": "false" });
        res.end('{"error":{"message":"from the server"}}');
      } else if (model === "breaks") {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write('event: message_start\ndata: {"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"x","content":[],"usage":{"input_tokens":1,"output_tokens":1}}}\n\n', () => res.destroy());
      }
    }).listen(0, "127.0.0.1");
    await once(server, "listening");
  });
  afterAll(() => {
    server.closeAllConnections();
    server.close();
  });
  beforeEach(async () => {
    harness = createTestHarness();
    const mod = (await load()) as { default: new (options: unknown) => Client };
    expect(patch(harness.sdk, mod)).toBe(true);
    client = new mod.default({ apiKey: "offline-test-key", baseURL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, maxRetries: 0 });
  });
  afterEach(() => openai.unpatch());

  const everyMissed: Missed[] = [
    ["does nothing with it", warning(name, REFUSED), (client) => void create(client)],
    ["aborts it", warning(name, "APIUserAbortError"), async (client) => {
      const gone = new AbortController();
      void create(client, "held", { signal: gone.signal });
      await wait(20);
      gone.abort();
    }],
    ...missed,
  ];
  it.each(everyMissed)("gets a warning from Struct, and none from Node, if the app %s", async (_, expected, run) => {
    await run(client);
    await settled();
    expect(warned()).toEqual([expected]);
    expect(reported).toEqual([]);
  });

  it("gets one warning for each kind of call", async () => {
    for (const [, , run] of [...everyMissed, ...everyMissed]) await run(client);
    await settled(2 * everyMissed.length);
    const kinds = new Set(everyMissed.map(([, expected]) => kindOf(expected)));
    expect(kinds.size).toBe(2);
    expect(warned().map(kindOf).sort()).toEqual([...kinds].sort());
    expect(reported).toEqual([]);
  });

  const everyLate: Late[] = [["a call", warning(name, REFUSED), (client) => {
    const call = create(client);
    return () => call;
  }], ...late];
  it.each(everyLate)("gets a warning if the app comes for %s later, and still reaches the app", async (_, expected, start) => {
    const comeBack = start(client);
    await settled();
    expect(warned()).toEqual([expected]);
    await expect(comeBack()).rejects.toMatchObject({ status: 400 });
    await wait(10);
    expect(warned()).toEqual([expected]);
    expect(reported).toEqual([]);
  });

  it.each(everyLate)("still reaches an app that comes for %s later and whose console throws", async (_, expected, start) => {
    const uncaught = vi.fn();
    process.prependOnceListener("uncaughtException", uncaught);
    console_.mockImplementation(() => { throw new Error("from the app's console"); });
    const comeBack = start(client);
    await settled();
    process.off("uncaughtException", uncaught);
    expect(warned()).toEqual([expected]);
    await expect(comeBack()).rejects.toMatchObject({ status: 400 });
    expect(uncaught).not.toHaveBeenCalled();
    expect(reported).toEqual([]);
  });

  it("is left to Node if the app only asks for the raw response", async () => {
    void create(client).asResponse();
    await settled();
    expect(reported).toEqual(["BadRequestError"]);
    expect(warned()).toEqual([]);
  });

  it.each<Case>([
    ["awaits it", (client) => create(client).catch(() => undefined)],
    ["comes a few ticks later for one that fails at once", (client) => {
      const call = create(client, "refused", { signal: AbortSignal.abort() });
      queueMicrotask(() => process.nextTick(() => process.nextTick(() => void call.catch(() => undefined))));
    }],
    ["awaits the raw response", (client) => create(client).asResponse().catch(() => undefined)],
    ["awaits the answer with its response", (client) => create(client).withResponse().catch(() => undefined)],
    ["takes the package's own promise of the request", (client) => create(client).responsePromise.catch(() => undefined)],
    ["puts another promise in its place", (client) => {
      const call = create(client);
      call.responsePromise = call.responsePromise.then();
      return call.catch(() => undefined);
    }],
    ["replaces a method of the call", (client) => {
      const call = create(client);
      const { asResponse } = call;
      call.asResponse = () => asResponse.call(call);
      return call.asResponse().catch(() => undefined);
    }],
    ...handled,
  ])("gets no warning if the app %s", async (_, run) => {
    await run(client);
    await settled();
    expect(warned()).toEqual([]);
    expect(reported).toEqual([]);
  });
});

describe("a failed call that Struct can't follow", () => {
  class Call {
    constructor(readonly responsePromise: Promise<unknown>) {}
    parse() { return this.responsePromise; }
    asResponse() { return this.responsePromise; }
    then(...handlers: any[]) { return this.parse().then(...handlers); }
  }
  /** A call like the packages' own, but another tool or a later release has given it `methods`. */
  const callWith = (methods: (request: Promise<unknown>) => object): any => {
    const request = Promise.reject(new Error("refused"));
    const call = Object.assign(new Call(request), methods(request));
    observeAnswer(call, { parsed() {}, unseen() {}, failed() {} }, "test", defaultInternalLogger, RESPOND);
    return call;
  };

  it("gets a warning if the app does nothing with it", async () => {
    callWith(() => ({}));
    await wait(10);
    expect(warned()).toEqual([warning(RESPOND, "Error")]);
    expect(reported).toEqual([]);
  });

  it.each<[string, () => Promise<unknown>]>([
    ["with a method Struct doesn't know", () => callWith((request) => ({ ready: () => request.then() })).ready()],
    ["with another kind of promise", () => callWith((request) => ({ _thenUnwrap: () => request.then() }))._thenUnwrap()],
  ])("gets no warning if the app waits %s", async (_, waitForIt) => {
    await waitForIt().catch(() => undefined);
    await wait(10);
    expect(warned()).toEqual([]);
    expect(reported).toEqual([]);
  });
});
