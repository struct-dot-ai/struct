/** `stream()` runs the app's listeners while it reads. A call the app makes in one is its own. */
import { createRequire } from "node:module";

import { describe, expect, it } from "vitest";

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

async function fetch(_url: unknown, init: { body: string }): Promise<Response> {
  if (!JSON.parse(init.body).stream)
    return Response.json({ ...message, content: [], usage: { input_tokens: 30, output_tokens: 5 } });
  const body = events.map((event) => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join("");
  return new Response(body, { headers: { "content-type": "text/event-stream" } });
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
    const messages = api(new mod.Anthropic({ apiKey: "test-key", maxRetries: 0, fetch }));
    const stream = messages.stream(params);
    const call = new Promise((resolve) => stream.once(event, () => resolve(messages.create(params))));
    await stream.done();
    await call;
    const usage = ["gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"];
    const counts = findSpans(spanExporter, "chat claude-x").map((span) => usage.map((name) => getAttr(span, name)));
    expect(counts).toHaveLength(2);
    expect(counts).toEqual(expect.arrayContaining([[11, 7], [30, 5]]));
  });
});
