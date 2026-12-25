/**
 * An app gets the same response with Struct on as without it, however it reads a model call, and
 * the call is still recorded. A response body can be read only once, so Struct reading it first
 * breaks `.asResponse()` and OpenAI's `responses.parse()`.
 *
 * Runs the oldest and newest supported release of each package against a real HTTP server.
 */
import { once } from "node:events";
import { createServer, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { SpanStatusCode } from "@opentelemetry/api";
import { hrTimeToMilliseconds } from "@opentelemetry/core";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import * as anthropic from "../../src/integrations/anthropic.js";
import * as openai from "../../src/integrations/openai.js";
import { observeAnswer, type AnswerObserver } from "../../src/observe-answer.js";
import { createTestHarness, findSpans, type TestHarness } from "../helpers/span-assertions.js";

interface Call extends PromiseLike<any> {
  asResponse(): Promise<Response>;
  withResponse(): Promise<{ data: any; response: Response }>;
}

const PLACE = '{"city":"Paris"}';

const anthropicCalls = {
  patch: anthropic.patchCopy,
  create: (client: any, extra = {}): Call =>
    client.messages.create({ model: "ok", max_tokens: 9, messages: [{ role: "user", content: "hi" }], ...extra }),
  textOf: (message: any): string => message.content[0].text,
  body: {
    id: "msg_1", type: "message", role: "assistant", model: "ok", stop_reason: "end_turn",
    content: [{ type: "text", text: PLACE }], usage: { input_tokens: 11, output_tokens: 7 },
  },
};
const openaiCalls = {
  patch: openai.patchCopy,
  create: (client: any, extra = {}): Call => client.responses.create({ model: "ok", input: "hi", ...extra }),
  textOf: (response: any): string => response.output[0].content[0].text,
  body: {
    id: "resp_1", object: "response", model: "ok", status: "completed",
    output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: PLACE, annotations: [] }] }],
    usage: { input_tokens: 11, output_tokens: 7, total_tokens: 18 },
  },
};
const packages = [
  { release: "@anthropic-ai/sdk 0.30", load: () => import("@anthropic-ai/sdk"), ...anthropicCalls },
  { release: "@anthropic-ai/sdk 1.25", load: () => import("anthropic-v1" as string), ...anthropicCalls },
  { release: "openai 4.87", load: () => import("openai-v4" as string), ...openaiCalls },
  { release: "openai 7.82", load: () => import("openai-v7" as string), ...openaiCalls },
];
const place = { type: "json_schema", name: "place", strict: true, schema: { type: "object" } };
const parse = (client: any, { model = "ok", format = place } = {}): Call =>
  client.responses.parse({ model, input: "hi", text: { format } });
/** What `zodTextFormat()` returns: the schema, with the app's own parser attached. */
const parsedBy = (parser: (text: string) => unknown) =>
  Object.defineProperties({ ...place }, {
    $brand: { value: "auto-parseable-response-format" },
    $parseRaw: { value: parser },
  });

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe.each(packages)("$release", ({ release, load, patch, create, textOf, body }) => {
  let server: Server;
  let harness: TestHarness;
  let client: any;
  let requests = 0;
  /** What `fetch` returned, in order: the response objects the app must get. */
  let fetched: Response[] = [];
  /** Sends the body of a `held` call. Until then only its headers have gone out. */
  let sendBody = () => {};

  const records = (): ReadableSpan[] => findSpans(harness.spanExporter, "chat ");
  const tokens = () => records().map((span) => span.attributes["gen_ai.usage.input_tokens"]);
  const recorded = () => expect.poll(() => records().length);
  const arrived = () => expect.poll(() => fetched.length).toBe(1);

  beforeAll(async () => {
    const answer = (model: string, res: ServerResponse): void => {
      const text = model === "not JSON" ? model : PLACE;
      const json = JSON.stringify(body).replace(JSON.stringify(PLACE), JSON.stringify(text));
      if (model === "refused") {
        res.writeHead(400, { "content-type": "application/json", "x-should-retry": "false" });
        res.end('{"error":{"message":"from the server"}}');
      } else if (model === "streamed") {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n');
      } else {
        res.writeHead(200, { "content-type": "application/json", "content-length": String(json.length) });
        if (model === "cut once" && requests === 1) {
          res.write(json.slice(0, 20), () => res.destroy());
        } else if (model === "held") {
          res.flushHeaders();
          sendBody = () => res.end(json);
        } else {
          res.end(json);
        }
      }
    };
    server = createServer(async (req, res) => {
      requests += 1;
      let sent = "";
      for await (const chunk of req) sent += chunk;
      answer(JSON.parse(sent).model, res);
    }).listen(0, "127.0.0.1");
    await once(server, "listening");
  });
  afterAll(() => {
    server.closeAllConnections();
    server.close();
  });

  beforeEach(async () => {
    harness = createTestHarness();
    const mod = (await load()) as { default: new (options: unknown) => any };
    expect(patch(harness.sdk, mod)).toBe(true);
    requests = 0;
    fetched = [];
    const { port } = server.address() as AddressInfo;
    client = new mod.default({
      apiKey: "offline-test-key",
      baseURL: `http://127.0.0.1:${port}`,
      maxRetries: 0,
      fetch: async (...args: Parameters<typeof fetch>) => {
        const response = await fetch(...args);
        fetched.push(response);
        return response;
      },
    });
  });
  afterEach(() => openai.unpatch());

  it("hands over the raw response before its body arrives, unread", async () => {
    const raw = await create(client, { model: "held" }).asResponse();
    expect(raw).toBe(fetched[0]);
    await recorded().toBe(1);
    expect(raw.bodyUsed).toBe(false);
    sendBody();
    expect(textOf(await raw.json())).toBe(PLACE);
    expect(requests).toBe(1);
    expect(records()).toHaveLength(1);
    expect(records()[0]!.status.code).toBe(SpanStatusCode.OK);
    expect(tokens()).toEqual([undefined]);
  });

  it.each<[string, (raw: Response) => Promise<string>]>([
    ["as text", (raw) => raw.text()],
    ["as a stream", async (raw) => {
      let text = "";
      for await (const chunk of raw.body!) text += new TextDecoder().decode(chunk);
      return text;
    }],
    ["twice, from a clone", async (raw) => {
      const copy = raw.clone();
      expect(await copy.text()).toBe(JSON.stringify(body));
      return raw.text();
    }],
    ["late", async (raw) => {
      await pause(50);
      return raw.text();
    }],
  ])("lets the app read the raw response %s", async (_how, read) => {
    expect(await read(await create(client).asResponse())).toBe(JSON.stringify(body));
    await recorded().toBe(1);
  });

  it("rejects like the package does when the status is an error", async () => {
    await expect(create(client, { model: "refused" }).asResponse()).rejects.toMatchObject({ status: 400 });
    await recorded().toBe(1);
    expect(records()[0]!.status.code).toBe(SpanStatusCode.ERROR);
  });

  it("records token counts whenever the app gets the parsed answer", async () => {
    expect(textOf(await create(client))).toBe(PLACE);
    const { data, response } = await create(client).withResponse();
    expect(textOf(data)).toBe(PLACE);
    expect(response).toBe(fetched[1]);
    const call = create(client);
    expect((await call.asResponse()).status).toBe(200);
    expect(textOf(await call)).toBe(PLACE);
    expect(requests).toBe(3);
    expect(tokens()).toEqual([11, 11, 11]);
  });

  it("records a call in full when its answer arrives, though the app comes for it later", async () => {
    const call = create(client, { model: "held" });
    await arrived();
    await pause(60);
    expect(records()).toHaveLength(0);
    sendBody();
    await recorded().toBe(1);
    expect(tokens()).toEqual([11]);
    expect(hrTimeToMilliseconds(records()[0]!.duration)).toBeGreaterThan(55);
    expect(textOf(await call)).toBe(PLACE);
    expect([requests, records().length]).toEqual([1, 1]);
  });

  it("gives the parsed answer to an app that took the raw response a while before", async () => {
    const call = create(client);
    expect((await call.asResponse()).status).toBe(200);
    await pause(20);
    expect(textOf(await call)).toBe(PLACE);
    expect(requests).toBe(1);
    expect(tokens()).toEqual([undefined]);
  });

  it("leaves a body that is cut off to the app that took the raw response", async () => {
    const raw = await create(client, { model: "cut once" }).asResponse();
    await expect(raw.text()).rejects.toThrow("terminated");
    await recorded().toBe(1);
    expect(requests).toBe(1);
    expect(records()[0]!.status.code).toBe(SpanStatusCode.OK);
    expect(tokens()).toEqual([undefined]);
  });

  it("frees a finished call's record while the app keeps the promise", async () => {
    openai.unpatch();
    const kept: Call[] = [];
    const finish = async (use: (call: Call) => unknown): Promise<WeakRef<AnswerObserver>> => {
      const call = create(client);
      kept.push(call);
      const ended = vi.fn();
      // In the SDK, these three hold the span.
      const observer = { parsed: () => ended(), unseen: () => ended(), failed: () => ended() };
      observeAnswer(call, observer, "test", { info() {}, warn() {}, debug() {} });
      await use(call);
      await expect.poll(() => ended.mock.calls.length).toBe(1);
      return new WeakRef(observer);
    };
    const observers = [
      await finish((call) => call),
      await finish((call) => call.asResponse()),
      await finish(() => {}),
    ];
    await pause(20);
    setFlagsFromString("--expose-gc");
    runInNewContext("gc")();
    expect(kept).toHaveLength(3);
    expect(observers.filter((observer) => observer.deref())).toHaveLength(0);
  });

  it.runIf(create === openaiCalls.create)("lets responses.parse() read the body", async () => {
    expect((await parse(client)).output_parsed).toEqual({ city: "Paris" });
    expect(textOf((await parse(client).withResponse()).data)).toBe(PLACE);
    expect(textOf(await (await parse(client).asResponse()).json())).toBe(PLACE);
    expect(requests).toBe(3);
    await recorded().toBe(3);
    expect(tokens()).toEqual([11, 11, undefined]);
  });

  it.runIf(create === openaiCalls.create).each([
    ["works, and the app awaits later", { fails: false, awaits: true }],
    ["throws, and the app awaits later", { fails: true, awaits: true }],
    ["works, and the app never awaits", { fails: false, awaits: false }],
    ["throws, and the app never awaits", { fails: true, awaits: false }],
  ])("runs the app's parser once, when the whole answer is here: it %s", async (_what, { fails, awaits }) => {
    const unhandled = vi.fn();
    process.on("unhandledRejection", unhandled);
    const parser = vi.fn((text: string) => {
      if (fails) throw new Error("no such city");
      return JSON.parse(text);
    });
    const call = parse(client, { model: "held", format: parsedBy(parser) });
    await arrived();
    await pause(30);
    expect(parser).not.toHaveBeenCalled();
    sendBody();
    await recorded().toBe(1);
    await pause(10);
    expect(parser).toHaveBeenCalledTimes(1);
    if (awaits) {
      const got = await call.then((response) => response.output_parsed, String);
      expect(got).toEqual(fails ? "Error: no such city" : { city: "Paris" });
      expect(parser).toHaveBeenCalledTimes(1);
    }
    process.off("unhandledRejection", unhandled);
    expect(unhandled).not.toHaveBeenCalled();
    expect([requests, records().length]).toEqual([1, 1]);
    expect(records()[0]!.status.code).toBe(SpanStatusCode.OK);
    expect(tokens()).toEqual([11]);
  });

  it.runIf(create === openaiCalls.create).each([
    ["the answer isn't the JSON it expects", { model: "not JSON" }],
    ["the app's own parser throws", { format: parsedBy(() => { throw new Error("no such city"); }) }],
  ])("records the model's answer as a success when %s", async (_why, options) => {
    const failure = () => parse(client, options).then(() => "no failure", String);
    const withStruct = await failure();
    expect(records()[0]!.status.code).toBe(SpanStatusCode.OK);
    expect(tokens()).toEqual([11]);
    openai.unpatch();
    expect(withStruct).toBe(await failure());
    expect([requests, records().length]).toEqual([2, 1]);
  });

  it.runIf(release === "@anthropic-ai/sdk 1.25")("leaves the package free to retry a body that was cut off", async () => {
    // It stops retrying once anything calls `.asResponse()`, so Struct must not.
    const call = create(client.withOptions({ maxRetries: 1 }), { model: "cut once" });
    expect(textOf(await call)).toBe(PLACE);
    expect(requests).toBe(2);
    expect(tokens()).toEqual([11]);
  });

  it.runIf(create === anthropicCalls.create)("records a streamed call whose raw response the app takes", async () => {
    const raw = await create(client, { model: "streamed", stream: true }).asResponse();
    expect(raw).toBe(fetched[0]);
    expect(await raw.text()).toContain("message_stop");
    await recorded().toBe(1);
    expect(records()[0]!.status.code).toBe(SpanStatusCode.OK);
  });
});
