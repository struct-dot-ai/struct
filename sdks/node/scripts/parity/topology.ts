/**
 * Cross-language parity harness — TS side.
 *
 * Drives `StructCallbackHandler` directly (bypassing LangChain itself) with a
 * fixed, scripted topology, then dumps a normalized JSON description of every
 * emitted span to stdout. `topology.py` drives the equivalent Python handler
 * with the SAME run-id/tool-call-id literals so the two dumps can be
 * deep-compared byte-for-byte (module `compare.mjs`) after normalization.
 *
 * Topology (identical to topology.py — see that file's docstring):
 *   invoke_agent "omni" (session S)
 *     -> chat#1 model "m"            returns tool_calls [read_file:toolu_1, read_file:toolu_2]
 *     -> execute_tool read_file (toolu_1)
 *     -> execute_tool read_file (toolu_2)
 *     -> chat#2 model "m"            final answer, no tool calls
 *     -> invoke_agent "bi" (nested)
 *          -> chat#3 model "m"
 *
 * Run ids and tool-call ids are fixed literals shared with topology.py so
 * the two topologies are byte-identical modulo language syntax.
 */
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  type ReadableSpan,
} from "@opentelemetry/sdk-trace-base";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import { StructCallbackHandler } from "../../src/integrations/langchain-callback.js";
import { normalizeSpans, printNormalized } from "./normalize.js";

// Fixed run/tool-call ids — MUST match topology.py's literals exactly.
const RUN_OMNI = "00000000-0000-0000-0000-000000000001";
const RUN_CHAT1 = "00000000-0000-0000-0000-000000000002";
const RUN_TOOL1 = "00000000-0000-0000-0000-000000000003";
const RUN_TOOL2 = "00000000-0000-0000-0000-000000000004";
const RUN_CHAT2 = "00000000-0000-0000-0000-000000000005";
const RUN_BI = "00000000-0000-0000-0000-000000000006";
const RUN_CHAT3 = "00000000-0000-0000-0000-000000000007";
const RUN_TOOL3 = "00000000-0000-0000-0000-000000000008";

const TOOLU_1 = "toolu_1";
const TOOLU_2 = "toolu_2";
const TOOLU_3 = "toolu_3";
const SESSION = "S";
const MODEL = "m";

/** A minimal fake LangChain-message-like object — enough for
 * `langchainMessageToRoleAndParts` (keyed off `_getType()`) to classify it
 * without depending on `@langchain/core` message classes (framework
 * independence — see task brief). */
function fakeMessage(
  kind: "human" | "ai" | "tool",
  content: string,
  extra: Record<string, unknown> = {}
): Record<string, unknown> {
  return {
    _getType: () => kind,
    content,
    ...extra,
  };
}

function main(): void {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "parity-harness",
    endpoint: "http://localhost:4318",
    contentCapture: ContentCaptureMode.SpanAndEvent,
  });

  const exporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(exporter));

  const tracer = sdk.getTracer("struct-sdk-langchain");
  const logger = sdk.emitEvents ? sdk.getLogger("struct-sdk-langchain") : undefined;
  const handler = new StructCallbackHandler(sdk, tracer, logger);

  // ── invoke_agent "omni" ────────────────────────────────────────────────
  handler.handleChainStart(
    { id: ["langchain", "graph", "CompiledStateGraph"] },
    { messages: [fakeMessage("human", "please read two files")] },
    RUN_OMNI,
    undefined,
    undefined,
    { thread_id: SESSION },
    undefined,
    "omni"
  );

  // ── chat#1 -> tool_calls [read_file:toolu_1, read_file:toolu_2] ────────
  handler.handleChatModelStart(
    { id: ["langchain", "chat_models", "ChatAnthropic"] },
    [[fakeMessage("human", "please read two files")]],
    RUN_CHAT1,
    RUN_OMNI,
    { invocation_params: { model: MODEL, temperature: 0.5 } },
    undefined,
    { thread_id: SESSION }
  );
  handler.handleLLMEnd(
    {
      generations: [
        [
          {
            text: "",
            message: {
              _getType: () => "ai",
              content: "",
              tool_calls: [
                { name: "read_file", id: TOOLU_1, args: { path: "a.txt" } },
                { name: "read_file", id: TOOLU_2, args: { path: "b.txt" } },
                { name: "lookup", id: TOOLU_3, args: { entity: "x" } },
              ],
              usage_metadata: { input_tokens: 10, output_tokens: 5 },
              response_metadata: { model_name: MODEL, finish_reason: "tool_calls", id: "resp_1" },
              id: "resp_1",
            },
          },
        ],
      ],
    },
    RUN_CHAT1
  );

  // ── execute_tool read_file (toolu_1) ───────────────────────────────────
  handler.handleToolStart(
    { id: ["langchain", "tools", "StructuredTool"], name: "read_file" },
    JSON.stringify({ path: "a.txt" }),
    RUN_TOOL1,
    RUN_OMNI,
    undefined,
    { thread_id: SESSION, tool_call_id: TOOLU_1 },
    "read_file"
  );
  handler.handleToolEnd("contents of a.txt", RUN_TOOL1);

  // ── execute_tool read_file (toolu_2) ───────────────────────────────────
  handler.handleToolStart(
    { id: ["langchain", "tools", "StructuredTool"], name: "read_file" },
    JSON.stringify({ path: "b.txt" }),
    RUN_TOOL2,
    RUN_OMNI,
    undefined,
    { thread_id: SESSION, tool_call_id: TOOLU_2 },
    "read_file"
  );
  handler.handleToolEnd("contents of b.txt", RUN_TOOL2);

  // ── execute_tool lookup (toolu_3) — fails BY VALUE (status="error") ────
  // Exercises the tool_error path (ERROR status + error.type="tool_error")
  // so parity actually asserts the in-band failure contract. Plain object,
  // NOT a @langchain/core ToolMessage — the harness is framework-independent
  // and the SDK helpers are duck-typed by design.
  handler.handleToolStart(
    { id: ["langchain", "tools", "StructuredTool"], name: "lookup" },
    JSON.stringify({ entity: "x" }),
    RUN_TOOL3,
    RUN_OMNI,
    undefined,
    { thread_id: SESSION, tool_call_id: TOOLU_3 },
    "lookup"
  );
  handler.handleToolEnd(
    { status: "error", content: "entity not found", tool_call_id: TOOLU_3 },
    RUN_TOOL3
  );

  // ── chat#2 -> final answer, no tool calls ──────────────────────────────
  handler.handleChatModelStart(
    { id: ["langchain", "chat_models", "ChatAnthropic"] },
    [[fakeMessage("human", "please read two files")]],
    RUN_CHAT2,
    RUN_OMNI,
    { invocation_params: { model: MODEL, temperature: 0.5 } },
    undefined,
    { thread_id: SESSION }
  );
  handler.handleLLMEnd(
    {
      generations: [
        [
          {
            text: "done",
            message: {
              _getType: () => "ai",
              content: "Both files read.",
              usage_metadata: { input_tokens: 20, output_tokens: 8 },
              response_metadata: { model_name: MODEL, finish_reason: "end_turn", id: "resp_2" },
              id: "resp_2",
            },
          },
        ],
      ],
    },
    RUN_CHAT2
  );

  // ── invoke_agent "bi" (nested subagent under omni) ─────────────────────
  handler.handleChainStart(
    { id: ["langchain", "graph", "CompiledStateGraph"] },
    { messages: [fakeMessage("human", "summarize")] },
    RUN_BI,
    RUN_OMNI,
    undefined,
    undefined,
    undefined,
    "bi"
  );

  // ── chat#3 (under "bi") ─────────────────────────────────────────────────
  handler.handleChatModelStart(
    { id: ["langchain", "chat_models", "ChatAnthropic"] },
    [[fakeMessage("human", "summarize")]],
    RUN_CHAT3,
    RUN_BI,
    { invocation_params: { model: MODEL, temperature: 0.5 } },
    undefined,
    undefined
  );
  handler.handleLLMEnd(
    {
      generations: [
        [
          {
            text: "summary",
            message: {
              _getType: () => "ai",
              content: "Summary.",
              usage_metadata: { input_tokens: 6, output_tokens: 3 },
              response_metadata: { model_name: MODEL, finish_reason: "end_turn", id: "resp_3" },
              id: "resp_3",
            },
          },
        ],
      ],
    },
    RUN_CHAT3
  );

  handler.handleChainEnd({}, RUN_BI);
  handler.handleChainEnd({}, RUN_OMNI);

  const spans: ReadableSpan[] = exporter.getFinishedSpans();
  const normalized = normalizeSpans(
    spans.map((s) => ({
      name: s.name,
      kind: SpanKindName(s.kind),
      attributes: s.attributes as Record<string, unknown>,
      parentSpanId: parentIdOf(s),
      spanId: s.spanContext().spanId,
      status: SpanStatusName(s.status.code),
    }))
  );
  printNormalized(normalized);
}

function parentIdOf(s: ReadableSpan): string | undefined {
  // otel-js ReadableSpan exposes the parent span id as `parentSpanId` (older
  // sdk-trace-base) or `parentSpanContext.spanId` (newer). Support both so
  // this script isn't pinned to one @opentelemetry/sdk-trace-base minor.
  const anySpan = s as unknown as {
    parentSpanId?: string;
    parentSpanContext?: { spanId?: string };
  };
  return anySpan.parentSpanId ?? anySpan.parentSpanContext?.spanId;
}

function SpanKindName(kind: number): string {
  // @opentelemetry/api SpanKind enum: INTERNAL=0, SERVER=1, CLIENT=2, PRODUCER=3, CONSUMER=4
  const names = ["INTERNAL", "SERVER", "CLIENT", "PRODUCER", "CONSUMER"];
  return names[kind] ?? String(kind);
}

function SpanStatusName(code: number): string {
  // @opentelemetry/api SpanStatusCode enum: UNSET=0, OK=1, ERROR=2 — names
  // match python's opentelemetry.trace.StatusCode enum names exactly.
  const names = ["UNSET", "OK", "ERROR"];
  return names[code] ?? String(code);
}

main();
