/** `stream()` runs the app's listeners while it reads. A call the app makes in one is its own. */
import { createRequire } from "node:module";

import { SpanStatusCode } from "@opentelemetry/api";
import { describe, expect, it } from "vitest";

import { runWithContext } from "../../src/context.js";
import { patchCopy } from "../../src/integrations/anthropic.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { findSpans, getAttr } from "../helpers/span-assertions.js";

const load = createRequire(import.meta.url);
const params = { model: "claude-x", max_tokens: 16, messages: [{ role: "user", content: "hi" }] };
const message = { id: "msg_1", type: "message", role: "assistant", model: "claude-x" };
const events = [
  { type: "message_start", message: { ...message, content: [], usage: { input_tokens: 11, output_tokens: 1 } } },
  { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
  { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hello" } },
  { type: "content_block_stop", index: 0 },
  { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 } },
  { type: "message_stop" },
];

const encode = (event: { type: string }) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`;

function answering(end?: "error" | "abort") {
  return async (_url: unknown, init: { body: string; signal: AbortSignal }): Promise<Response> => {
    const { stream, model } = JSON.parse(init.body);
    if (!stream)
      return Response.json({ ...message, model, content: [], usage: { input_tokens: 30, output_tokens: 5 } });
    const body = (end ? events.slice(0, 3) : events).map(encode).join("");
    const headers = { "content-type": "text/event-stream" };
    if (!end) return new Response(body, { headers });
    if (end === "error") {
      const failure = { type: "error", error: { type: "overloaded_error", message: "Overloaded" } };
      return new Response(body + encode(failure), { headers });
    }
    return new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(new TextEncoder().encode(body + encode({ type: "ping" })));
        init.signal.addEventListener("abort", () => controller.error(new DOMException("Aborted", "AbortError")));
      },
    }), { headers });
  };
}

describe.each<[string, string, (client: any) => any]>([
  ["0.30 messages.stream()", "@anthropic-ai/sdk", (client) => client.messages],
  ["1.25 messages.stream()", "anthropic-v1", (client) => client.messages],
  ["1.25 beta.messages.stream()", "anthropic-v1", (client) => client.beta.messages],
])("a listener on @anthropic-ai/sdk %s", (_form, library, api) => {
  it.each(["connect", "text", "finalMessage", "end"])("gives a call the app makes on %s its own span", async (event) => {
    const { sdk, spanExporter } = await setupBoth();
    const mod = load(library);
    patchCopy(sdk, mod);
    const messages = api(new mod.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch: answering() }));
    const stream = messages.stream(params);
    const call = new Promise((resolve) => stream.once(event, () => resolve(messages.create(params))));
    await stream.done();
    await call;
    const usage = ["gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"];
    const counts = findSpans(spanExporter, "chat claude-x").map((span) => usage.map((name) => getAttr(span, name)));
    expect(counts).toHaveLength(2);
    expect(counts).toEqual(expect.arrayContaining([[11, 7], [30, 5]]));
  });

  it.each(["error", "abort"] as const)("records a recovery call from %s without losing partial usage", async (event) => {
    const { sdk, spanExporter } = await setupBoth();
    const mod = load(library);
    patchCopy(sdk, mod);
    const messages = api(new mod.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch: answering(event) }));
    const stream = messages.stream(params);
    let text = "";
    let delivered: Error | undefined;
    let recovery: Promise<unknown> | undefined;
    stream.on("text", (chunk: string) => {
      text += chunk;
      if (event === "abort") stream.abort();
    });
    stream.once(event, (err: Error) => {
      delivered = err;
      recovery = messages.create({ ...params, model: "claude-recovery" });
    });
    const rejected = await stream.done().catch((err: Error) => err);
    expect(text).toBe("Hello");
    expect(delivered).toBeInstanceOf(event === "abort" ? mod.APIUserAbortError : mod.APIError);
    expect(rejected).toBe(delivered);
    await expect(recovery).resolves.toMatchObject({ model: "claude-recovery" });
    const spans = findSpans(spanExporter, "chat ");
    expect(spans.map((s) => [
      s.name, s.status.code, getAttr(s, "gen_ai.usage.input_tokens"), getAttr(s, "gen_ai.usage.output_tokens"),
    ])).toEqual([
      ["chat claude-x", SpanStatusCode.ERROR, 11, 1],
      ["chat claude-recovery", SpanStatusCode.OK, 30, 5],
    ]);
  });

  it("leaves a framework-owned stream and its listener under framework suppression", async () => {
    const { sdk, spanExporter } = await setupBoth();
    const mod = load(library);
    patchCopy(sdk, mod);
    const messages = api(new mod.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch: answering() }));
    const stream = runWithContext({ suppressGenAi: true }, () => messages.stream(params));
    const call = new Promise((resolve) => stream.once("text", () => resolve(messages.create(params))));
    await stream.done();
    await call;
    expect(findSpans(spanExporter, "chat ")).toHaveLength(0);
  });
});
