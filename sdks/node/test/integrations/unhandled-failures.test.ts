/**
 * Node reports a failed model call that nobody handles, and by default that stops the app. Struct
 * watches the same call, so it must not hide such a failure. It must not report a handled one either.
 *
 * Runs the oldest and newest supported release of each package against a real HTTP server.
 */
import { once } from "node:events";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { setTimeout as wait } from "node:timers/promises";

import { SpanStatusCode } from "@opentelemetry/api";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";

import * as anthropic from "../../src/integrations/anthropic.js";
import * as openai from "../../src/integrations/openai.js";
import { observeAnswer } from "../../src/observe-answer.js";
import { createTestHarness, findSpans, type TestHarness } from "../helpers/span-assertions.js";

type Client = any;
type Case = [how: string, run: (client: Client) => unknown];

const ask = { max_tokens: 9, messages: [{ role: "user", content: "hi" }] };
const format = { type: "json_schema", name: "p", strict: true, schema: { type: "object" } };
const drain = async (stream: AsyncIterable<unknown>) => { for await (const _ of stream); };
const stream = (client: Client, model = "refused") => client.messages.stream({ model, ...ask });

const anthropicCalls = {
  patch: anthropic.patchCopy,
  create: (client: Client, model = "refused", options = {}) => client.messages.create({ model, ...ask }, options),
  unhandled: [
    ["streams it", (client) => void client.messages.create({ model: "refused", stream: true, ...ask })],
    ["only listens for its text", (client) => void stream(client).on("text", () => undefined)],
    ["only listens for its text, and it breaks off", (client) => void stream(client, "breaks").on("text", () => undefined)],
    ["aborts its stream", async (client) => {
      const answer = stream(client, "held");
      await wait(20);
      answer.abort();
    }],
  ] as Case[],
  handled: [
    ["listens for its error", (client) => void stream(client).on("error", () => undefined)],
    ["listens for its abort", async (client) => {
      const answer = stream(client, "held").on("abort", () => undefined);
      await wait(20);
      answer.abort();
    }],
    ["awaits its last message", (client) => stream(client).finalMessage().catch(() => undefined)],
    ["loops over its stream", (client) => drain(stream(client)).catch(() => undefined)],
    ["loops over its stream, and it breaks off", (client) => drain(stream(client, "breaks")).catch(() => undefined)],
  ] as Case[],
};
const openaiCalls = {
  patch: openai.patchCopy,
  create: (client: Client, model = "refused", options = {}) => client.responses.create({ model, input: "hi" }, options),
  unhandled: [["parses it", (client) => void client.responses.parse({ model: "refused", input: "hi", text: { format } })]] as Case[],
  handled: [
    ["awaits the parsed answer", (client) => client.responses.parse({ model: "refused", input: "hi", text: { format } }).catch(() => undefined)],
    ["parses the raw response", (client) => client.responses.parse({ model: "refused", input: "hi", text: { format } }).asResponse().catch(() => undefined)],
  ] as Case[],
};

const vitest = process.listeners("unhandledRejection");
let reported: string[] = [];
let handledLater = 0;
const onReported = (error: unknown) => void reported.push((error as Error).constructor.name);
const onHandledLater = () => void handledLater++;
beforeEach(() => {
  reported = [];
  handledLater = 0;
  process.removeAllListeners("unhandledRejection").on("unhandledRejection", onReported).on("rejectionHandled", onHandledLater);
});
afterEach(() => {
  process.off("unhandledRejection", onReported).off("rejectionHandled", onHandledLater);
  for (const listener of vitest) process.on("unhandledRejection", listener);
});

describe.each([
  { release: "@anthropic-ai/sdk 0.30", load: () => import("@anthropic-ai/sdk"), ...anthropicCalls },
  { release: "@anthropic-ai/sdk 1.25", load: () => import("anthropic-v1" as string), ...anthropicCalls },
  { release: "openai 4.87", load: () => import("openai-v4" as string), ...openaiCalls },
  { release: "openai 7.82", load: () => import("openai-v7" as string), ...openaiCalls },
])("a failed call with $release", ({ load, patch, create, unhandled, handled }) => {
  let server: Server;
  let harness: TestHarness;
  let client: Client;
  const settled = async () => {
    await expect.poll(() => findSpans(harness.spanExporter, "chat ").length).toBe(1);
    await wait(40);
    expect(findSpans(harness.spanExporter, "chat ")[0]!.status.code).toBe(SpanStatusCode.ERROR);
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

  it.each<Case>([
    ["does nothing with it", (client) => void create(client)],
    ["aborts it", async (client) => {
      const gone = new AbortController();
      void create(client, "held", { signal: gone.signal });
      await wait(20);
      gone.abort();
    }],
    ["only asks for the raw response", (client) => void create(client).asResponse()],
    ...unhandled,
  ])("is reported once if the app %s", async (_, run) => {
    await run(client);
    await settled();
    expect(reported).toHaveLength(1);
  });

  it("is reported, and then as handled, if the app comes for it later", async () => {
    const call = create(client);
    await settled();
    expect([reported.length, handledLater]).toEqual([1, 0]);
    await expect(call).rejects.toMatchObject({ status: 400 });
    await wait(10);
    expect([reported.length, handledLater]).toEqual([1, 1]);
  });

  it.each<Case>([
    ["awaits it", (client) => create(client).catch(() => undefined)],
    ["comes for it a few ticks later", (client) => {
      const call = create(client);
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
  ])("isn't reported if the app %s", async (_, run) => {
    await run(client);
    await settled();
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
    observeAnswer(call, { parsed() {}, unseen() {}, failed() {} }, "test", { info() {}, warn() {}, debug() {} });
    return call;
  };

  it("is reported if the app does nothing with it", async () => {
    callWith(() => ({}));
    await wait(10);
    expect(reported).toEqual(["Error"]);
  });

  it.each<[string, () => Promise<unknown>]>([
    ["with a method Struct doesn't know", () => callWith((request) => ({ ready: () => request.then() })).ready()],
    ["with another kind of promise", () => callWith((request) => ({ _thenUnwrap: () => request.then() }))._thenUnwrap()],
  ])("isn't reported if the app waits %s", async (_, waitForIt) => {
    await waitForIt().catch(() => undefined);
    await wait(10);
    expect(reported).toEqual([]);
  });
});
