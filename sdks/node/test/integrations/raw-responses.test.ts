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
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";

import * as anthropic from "../../src/integrations/anthropic.js";
import * as openai from "../../src/integrations/openai.js";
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
const parse = (client: any): Call =>
  client.responses.parse({
    model: "ok",
    input: "hi",
    text: { format: { type: "json_schema", name: "place", strict: true, schema: { type: "object" } } },
  });

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
setFlagsFromString("--expose-gc");
const collectGarbage = runInNewContext("gc") as () => void;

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
      const json = JSON.stringify(body);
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

  it("lets the app come for the raw response after it arrived", async () => {
    const call = create(client);
    await arrived();
    await pause(50);
    expect(textOf(await (await call.asResponse()).json())).toBe(PLACE);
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

  it("leaves out the time a finished answer waited for the app", async () => {
    const startedAt = performance.now();
    const call = create(client);
    await arrived();
    await pause(200);
    await call;
    const elapsed = performance.now() - startedAt;
    expect(tokens()).toEqual([11]);
    expect(elapsed - hrTimeToMilliseconds(records()[0]!.duration)).toBeGreaterThan(150);
  });

  it("records a call the app never asked anything of", async () => {
    // In its own function, so no variable here keeps the promise.
    (() => void create(client))();
    await arrived();
    await expect.poll(() => {
      collectGarbage();
      return tokens();
    }).toEqual([undefined]);
  });

  it("waits for a slow body the app asked for, though the app kept no promise", async () => {
    let text = "";
    await (async () => {
      const call = create(client, { model: "held" });
      await arrived();
      await pause(20);
      void call.then((answer) => (text = textOf(answer)));
    })();
    for (let i = 0; i < 5; i++) {
      collectGarbage();
      await pause(5);
    }
    expect(records()).toHaveLength(0);
    sendBody();
    await recorded().toBe(1);
    expect(text).toBe(PLACE);
    expect(tokens()).toEqual([11]);
  });

  it("puts the call in a flush made as soon as the app has the raw response", async () => {
    await create(client).asResponse();
    void harness.sdk.flush(0);
    expect(tokens()).toEqual([undefined]);
  });

  it("puts a call the app never asked anything of in the last send, not in a flush", async () => {
    const call = create(client);
    await arrived();
    await pause(20);
    void harness.sdk.flush(0);
    expect(records()).toHaveLength(0);
    const stopped = harness.sdk.shutdown(0);
    expect(tokens()).toEqual([undefined]);
    await stopped;
    expect(textOf(await call)).toBe(PLACE);
  });

  it.runIf(create === openaiCalls.create)("lets responses.parse() read the body", async () => {
    expect((await parse(client)).output_parsed).toEqual({ city: "Paris" });
    expect(textOf((await parse(client).withResponse()).data)).toBe(PLACE);
    expect(textOf(await (await parse(client).asResponse()).json())).toBe(PLACE);
    expect(requests).toBe(3);
    await recorded().toBe(3);
    expect(tokens()).toEqual([11, 11, undefined]);
  });

  it.runIf(create === openaiCalls.create)("waits for a responses.parse() the app keeps for later", async () => {
    const call = parse(client);
    await arrived();
    for (let i = 0; i < 5; i++) {
      collectGarbage();
      await pause(5);
    }
    expect(records()).toHaveLength(0);
    expect(textOf(await call)).toBe(PLACE);
    expect(tokens()).toEqual([11]);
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
