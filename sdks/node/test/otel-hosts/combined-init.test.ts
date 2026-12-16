/**
 * The combined setup: an app's own `NodeSDK` (OpenTelemetry JS 2) with Struct's span processor,
 * plus `struct.init()` for agent spans, following the README recipe: the app's setup leaves
 * OpenTelemetry's OpenAI instrumentation out, so Struct's OpenAI integration alone owns the call.
 * A real OpenAI client makes one non-streaming Responses call, with only
 * its HTTP response faked.
 */
import { trace } from "@opentelemetry/api";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { NodeSDK } from "@opentelemetry/sdk-node";
import { InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { StructSDK } from "../../src/core.js";
import { structSpanProcessor } from "../../src/index.js";
import { patch, unpatch } from "../../src/integrations/openai.js";
import { makeOpenAIClient, responsesApiBody } from "../helpers/mock-openai.js";
import { structSpans } from "../helpers/otel-host.js";
import { OtlpSink } from "../helpers/otlp-sink.js";

let sink: OtlpSink;

beforeAll(async () => {
  sink = await OtlpSink.start();
});

afterAll(async () => {
  await unpatch();
  await sink.close();
});

describe("struct.init() alongside Struct's factories in the app's NodeSDK", () => {
  it("records one chat span with its usage once, under the app's request span", async () => {
    const hostSpans = new InMemorySpanExporter();
    const sdk = new NodeSDK({
      resource: resourceFromAttributes({ "service.name": "checkout-api" }),
      autoDetectResources: false,
      // The app's own instrumentations, without OpenTelemetry's OpenAI instrumentation.
      instrumentations: [],
      spanProcessors: [
        new SimpleSpanProcessor(hostSpans),
        structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint }),
      ],
    });
    sdk.start();
    const struct = new StructSDK();
    struct.init({ ingestKey: "pk-test", endpoint: sink.endpoint, serviceName: "checkout-api" });
    await struct.ready;
    await patch(struct);

    const client = makeOpenAIClient({
      body: responsesApiBody({
        usage: { input_tokens: 12, output_tokens: 3, total_tokens: 15, input_tokens_details: { cached_tokens: 0 } },
      }),
    });
    const tracer = trace.getTracer("checkout");
    await tracer.startActiveSpan("POST /checkout", async (root) => {
      await client.responses.create({ model: "gpt-5.5", input: "classify this order" });
      root.end();
    });
    // The in-memory exporter forgets what it holds when it shuts down.
    const hostSpanNames = hostSpans.getFinishedSpans().map((s) => s.name);
    await struct.shutdown(10_000);
    await sdk.shutdown();

    const spans = structSpans(sink);
    const request = spans.filter((s) => s.name === "POST /checkout");
    const chats = spans.filter((s) => s.name.startsWith("chat "));
    expect(request).toHaveLength(1);
    expect(chats).toHaveLength(1);
    expect(chats[0]!.parentSpanId).toBe(request[0]!.spanId);
    expect(chats[0]!.traceId).toBe(request[0]!.traceId);
    const inputTokens = spans.map((s) => s.attributes["gen_ai.usage.input_tokens"]).filter((v) => v !== undefined);
    const outputTokens = spans.map((s) => s.attributes["gen_ai.usage.output_tokens"]).filter((v) => v !== undefined);
    expect(inputTokens).toEqual([12]);
    expect(outputTokens).toEqual([3]);
    // The app's own exporter keeps its own spans; Struct's agent spans stay in init()'s providers.
    expect(hostSpanNames).toEqual(["POST /checkout"]);
  });
});
