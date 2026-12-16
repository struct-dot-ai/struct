#!/usr/bin/env node
/**
 * Dogfood test — emits a realistic span tree against a live ingest endpoint.
 *
 * Cases:
 *   1. Simple agent + tool (core SDK)
 *   2. Nested subagent (parent_session_id linkage)
 *   3. FIFO tool-call-id autofill
 *   4. Error recording
 *   5. LangChain DynamicTool (LangChain StructuredTool patch)
 *   6. LangChain createReactAgent with ChatAnthropic (full Pregel + BaseChatModel + tool patches)
 *
 * Usage:
 *   STRUCT_INGEST_KEY=pk-... \
 *   STRUCT_ENDPOINT=http://localhost:8080 \
 *   ANTHROPIC_API_KEY=sk-ant-... \
 *     node scripts/dogfood.mjs
 *
 * Set SKIP_REAL_AGENT=1 to skip case 6 (no API key required).
 */

import { randomUUID } from "node:crypto";
import { struct, ContentCaptureMode } from "../dist/esm/index.js";
import { pushPendingToolCalls } from "../dist/esm/context.js";

const ingestKey = process.env.STRUCT_INGEST_KEY;
if (!ingestKey) {
  console.error("ERROR: STRUCT_INGEST_KEY is required.");
  process.exit(1);
}

const endpoint = process.env.STRUCT_ENDPOINT ?? "http://localhost:8080";
const serviceName = process.env.SERVICE_NAME ?? "ts-sdk-dogfood";
const skipRealAgent = process.env.SKIP_REAL_AGENT === "1";
const anthropicKey = process.env.ANTHROPIC_API_KEY;

struct.init({
  ingestKey,
  serviceName,
  environment: "development",
  endpoint,
  contentCapture: ContentCaptureMode.SpanAndEvent,
});

// Wait a tick for auto-instrumentation to finish (it's fire-and-forget inside init)
await new Promise((r) => setTimeout(r, 100));

console.log(`Struct SDK initialized:
  service:  ${serviceName}
  endpoint: ${endpoint}\n`);

const runId = randomUUID().slice(0, 8);

// LangChain is imported AFTER struct.init() so patches are in place
const { DynamicTool } = await import("@langchain/core/tools");

// ─────────────────────────────────────────────────────────────────────────────
// Case 1: Simple agent + tool
// ─────────────────────────────────────────────────────────────────────────────
console.log(`[${runId}] Case 1: simple agent + tool`);
const sessionA = `dogfood-A-${runId}`;
await struct.agent(
  {
    name: "dogfood-simple",
    sessionId: sessionA,
    metadata: { run_id: runId, case: "simple" },
  },
  async () => {
    await struct.tool({ name: "search" }, async () => ["result-1", "result-2"]);
    await struct.tool(
      { name: "calculate", toolCallId: "tc_explicit_1" },
      async () => 42
    );
  }
);

// ─────────────────────────────────────────────────────────────────────────────
// Case 2: Nested subagent
// ─────────────────────────────────────────────────────────────────────────────
console.log(`[${runId}] Case 2: nested subagent`);
const sessionB = `dogfood-B-${runId}`;
await struct.agent(
  {
    name: "orchestrator",
    sessionId: sessionB,
    metadata: { run_id: runId, case: "nested" },
  },
  async () => {
    await struct.tool({ name: "prepare" }, async () => "ready");
    await struct.agent(
      { name: "research-subagent", sessionId: `${sessionB}-sub` },
      async () => {
        await struct.tool({ name: "lookup" }, async () => ["doc-a", "doc-b"]);
      }
    );
  }
);

// ─────────────────────────────────────────────────────────────────────────────
// Case 3: FIFO tool-call-id autofill
// ─────────────────────────────────────────────────────────────────────────────
console.log(`[${runId}] Case 3: tool-call-id FIFO autofill`);
const sessionC = `dogfood-C-${runId}`;
await struct.agent(
  {
    name: "autofill-test",
    sessionId: sessionC,
    metadata: { run_id: runId, case: "fifo" },
  },
  async () => {
    pushPendingToolCalls([
      ["search", "toolu_synthA"],
      ["search", "toolu_synthB"],
      ["calculate", "toolu_synthC"],
    ]);
    await struct.tool({ name: "search" }, async () => "A");
    await struct.tool({ name: "search" }, async () => "B");
    await struct.tool({ name: "calculate" }, async () => 100);
  }
);

// ─────────────────────────────────────────────────────────────────────────────
// Case 4: Error recording
// ─────────────────────────────────────────────────────────────────────────────
console.log(`[${runId}] Case 4: error recording`);
const sessionD = `dogfood-D-${runId}`;
try {
  await struct.agent(
    {
      name: "failing-agent",
      sessionId: sessionD,
      metadata: { run_id: runId, case: "error" },
    },
    async () => {
      await struct.tool({ name: "flaky" }, async () => {
        throw new Error("simulated tool failure");
      });
    }
  );
} catch {
  // expected
}

// ─────────────────────────────────────────────────────────────────────────────
// Case 5: LangChain DynamicTool standalone
// ─────────────────────────────────────────────────────────────────────────────
console.log(`[${runId}] Case 5: LangChain DynamicTool`);
const sessionE = `dogfood-E-${runId}`;
const weather = new DynamicTool({
  name: "weather",
  description: "Get weather for a city",
  func: async (city) => `Weather in ${city} is 72°F and sunny`,
});
await struct.agent(
  {
    name: "langchain-tool-agent",
    sessionId: sessionE,
    metadata: { run_id: runId, case: "langchain-tool" },
  },
  async () => {
    await weather.invoke("San Francisco");
    await weather.invoke({
      name: "weather",
      args: { input: "Tokyo" },
      id: "call_lc_dogfood",
      type: "tool_call",
    });
  }
);

// ─────────────────────────────────────────────────────────────────────────────
// Case 6: Full LangChain createReactAgent with ChatAnthropic
//   - BaseChatModel.invoke → `chat {model}` span (suppressed in favor of Anthropic's)
//   - Anthropic Messages.create → `chat {model}` span (the canonical one)
//   - StructuredTool.invoke → `execute_tool {name}` span
//   - Pregel.invoke → `invoke_agent {name}` span, thread_id → gen_ai.conversation.id
// ─────────────────────────────────────────────────────────────────────────────
const sessionF = `dogfood-F-${runId}`;
if (skipRealAgent || !anthropicKey) {
  console.log(
    `[${runId}] Case 6: SKIPPED (${skipRealAgent ? "SKIP_REAL_AGENT=1" : "ANTHROPIC_API_KEY not set"})`
  );
} else {
  console.log(`[${runId}] Case 6: LangChain createReactAgent + ChatAnthropic`);
  const { ChatAnthropic } = await import("@langchain/anthropic");
  const { createReactAgent } = await import("@langchain/langgraph/prebuilt");

  const model = new ChatAnthropic({
    apiKey: anthropicKey,
    model: "claude-haiku-4-5-20251001",
    temperature: 0,
  });

  const weatherLc = new DynamicTool({
    name: "get_weather",
    description: "Get the current weather for a city. Input should be a city name.",
    func: async (city) => {
      const data = {
        "san francisco": "68°F, Foggy",
        tokyo: "72°F, Clear",
        london: "58°F, Cloudy",
      };
      return data[city.toLowerCase()] ?? `Weather unknown for ${city}`;
    },
  });

  const agent = createReactAgent({
    llm: model,
    tools: [weatherLc],
  });

  await agent.invoke(
    {
      messages: [
        { role: "user", content: "What's the weather in Tokyo? Just one short sentence." },
      ],
    },
    { configurable: { thread_id: sessionF } }
  );
}

// ─────────────────────────────────────────────────────────────────────────────
// Flush and exit
// ─────────────────────────────────────────────────────────────────────────────
console.log(`\n[${runId}] Flushing spans...`);
await struct.shutdown();
console.log(`[${runId}] Done.

Verify in the Struct UI:
  service.name: ${serviceName}
  run_id: ${runId}

Sessions:
  ${sessionA}  Case 1 — simple  (expect: 1 invoke_agent + 2 execute_tool)
  ${sessionB}  Case 2 — nested  (expect: 2 invoke_agent with parent_session_id, 2 execute_tool)
  ${sessionC}  Case 3 — fifo    (expect: 1 invoke_agent + 3 execute_tool with autofilled IDs)
  ${sessionD}  Case 4 — error   (expect: 1 invoke_agent + 1 execute_tool, both ERROR)
  ${sessionE}  Case 5 — lc-tool (expect: 1 invoke_agent + 2 execute_tool via LangChain patch)${
    skipRealAgent || !anthropicKey
      ? ""
      : `
  ${sessionF}  Case 6 — react   (expect: invoke_agent from Pregel + chat from Anthropic + execute_tool from LangChain)`
  }
`);
