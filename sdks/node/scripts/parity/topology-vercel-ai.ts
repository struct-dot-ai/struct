/**
 * Cross-language parity harness — Vercel AI SDK topology, TS side.
 *
 * The same logical agent turn as `topology_vercel_ai.py`, through different
 * integrations: here the Vercel AI SDK (`generateText` with a tool, traced by
 * `@ai-sdk/otel` through Struct's tracer facade); on the Python side the OpenAI
 * Responses patch plus `struct.tool()`. Both run inside `struct.agent()`, so
 * both must produce Struct's shape:
 *
 *   invoke_agent "omni" (session S)
 *     -> chat model "m"                returns a read_file call (toolu_1)
 *     -> execute_tool read_file (toolu_1)
 *     -> chat model "m"                final answer
 *
 * Compared on the contract attribute keys only (`CONTRACT_ATTR_KEYS`): the
 * integrations legitimately add different extras.
 */
import { InMemorySpanExporter, SimpleSpanProcessor, type ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { generateText, stepCountIs, tool } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { z } from "zod";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import { patch, unpatch } from "../../src/integrations/vercel-ai.js";
import { CONTRACT_ATTR_KEYS, normalizeSpans, printNormalized } from "./normalize.js";

const SESSION = "S";
const MODEL = "m";
const TOOLU_1 = "toolu_1";

function usage(input: number, output: number) {
  return {
    inputTokens: { total: input, noCache: input, cacheRead: 0, cacheWrite: 0 },
    outputTokens: { total: output, text: output, reasoning: 0 },
  };
}

async function main(): Promise<void> {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "parity-harness",
    endpoint: "http://localhost:4318",
    contentCapture: ContentCaptureMode.EventOnly,
  });
  await sdk.ready;
  const exporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(exporter));
  await unpatch();
  await patch(sdk);

  let calls = 0;
  const model = new MockLanguageModelV4({
    provider: "openai.responses",
    modelId: MODEL,
    doGenerate: async () => {
      calls += 1;
      const common = { warnings: [], response: { id: `resp_${calls}`, modelId: MODEL, timestamp: new Date(0) } };
      if (calls === 1) {
        return {
          ...common,
          content: [{ type: "tool-call", toolCallId: TOOLU_1, toolName: "read_file", input: JSON.stringify({ path: "a.txt" }) }],
          finishReason: { unified: "tool-calls", raw: "tool_calls" },
          usage: usage(10, 5),
        };
      }
      return { ...common, content: [{ type: "text", text: "Done." }], finishReason: { unified: "stop", raw: "stop" }, usage: usage(12, 4) };
    },
  });

  await sdk.agent({ name: "omni", sessionId: SESSION }, () =>
    generateText({
      model,
      prompt: "please read a file",
      stopWhen: stepCountIs(3),
      tools: {
        read_file: tool({
          description: "Read a file.",
          inputSchema: z.object({ path: z.string() }),
          execute: async ({ path }: { path: string }) => `contents of ${path}`,
        }),
      },
    })
  );

  const spans: ReadableSpan[] = exporter.getFinishedSpans();
  printNormalized(
    normalizeSpans(
      spans.map((s) => ({
        name: s.name,
        kind: ["INTERNAL", "SERVER", "CLIENT", "PRODUCER", "CONSUMER"][s.kind] ?? String(s.kind),
        attributes: s.attributes as Record<string, unknown>,
        parentSpanId: (s as unknown as { parentSpanContext?: { spanId?: string } }).parentSpanContext?.spanId,
        spanId: s.spanContext().spanId,
        status: ["UNSET", "OK", "ERROR"][s.status.code] ?? String(s.status.code),
      })),
      CONTRACT_ATTR_KEYS
    )
  );
}

await main();
