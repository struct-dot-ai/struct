#!/usr/bin/env node
/**
 * Interactive LangGraph agent demo with Struct observability — TypeScript port
 * of sdks/python/tests/demo_langchain_agent.py.
 *
 * SUBAGENT pattern:
 *   - Orchestrator agent has tools: calculator + delegate_to_research
 *   - delegate_to_research invokes an inner ResearchAgent (another createReactAgent)
 *   - ResearchAgent has its own tools: search + get_weather
 *
 * Expected span hierarchy in the Struct UI:
 *
 *   invoke_agent Orchestrator (session_id=A)
 *     ├── chat claude-haiku-4-5-20251001
 *     ├── execute_tool delegate_to_research
 *     │   └── invoke_agent ResearchAgent (session_id=B, parent_session_id=A)
 *     │       ├── chat claude-haiku-4-5-20251001
 *     │       └── execute_tool get_weather
 *     └── chat claude-haiku-4-5-20251001
 *
 * Usage:
 *   export STRUCT_INGEST_KEY=pk-...
 *   export ANTHROPIC_API_KEY=sk-ant-...
 *   # optional:
 *   export STRUCT_ENDPOINT=https://ingest.struct.ai  # defaults to prod
 *
 *   node scripts/demo-langchain-agent.mjs
 */

import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline/promises";

const ingestKey = process.env.STRUCT_INGEST_KEY;
if (!ingestKey) {
  console.error("ERROR: STRUCT_INGEST_KEY not set.");
  process.exit(1);
}
if (!process.env.ANTHROPIC_API_KEY) {
  console.error("ERROR: ANTHROPIC_API_KEY not set.");
  process.exit(1);
}

const endpoint = process.env.STRUCT_ENDPOINT ?? "https://ingest.struct.ai";

// Initialize Struct SDK first — auto-instruments @anthropic-ai/sdk + @langchain/core + @langchain/langgraph
const { struct, ContentCaptureMode } = await import("../dist/esm/index.js");
struct.init({
  ingestKey,
  serviceName: "langchain-demo-agent-ts",
  environment: "development",
  endpoint,
  contentCapture: ContentCaptureMode.SpanAndEvent,
});
await struct.ready;
// Surface which integrations got patched so silent import failures aren't invisible
const { patchedIntegrations } = await import("../dist/esm/integrations/index.js");
console.log("Patched integrations:", Array.from(patchedIntegrations));

console.log(`Struct SDK initialized: endpoint=${endpoint}\n`);

// Import LangChain AFTER struct.init() so patches are applied.
//
// Use `tool()` from @langchain/core/tools — NOT `new DynamicTool({...})`.
// The `tool()` factory wraps the user function in
// AsyncLocalStorageProviderSingleton.runWithConfig(...), which is what lets
// a nested `runnable.invoke(...)` inside the tool body inherit the parent's
// callback chain (and, via our OTel handler, the parent's trace_id).
// DynamicTool doesn't do that wrap, so subagents spawned inside it would
// land in a separate trace.
const { ChatAnthropic } = await import("@langchain/anthropic");
const { tool } = await import("@langchain/core/tools");
const { z } = await import("zod");
const { createReactAgent } = await import("@langchain/langgraph/prebuilt");
const { MemorySaver } = await import("@langchain/langgraph");

const model = new ChatAnthropic({
  model: "claude-haiku-4-5-20251001",
  temperature: 0,
});

// Shared checkpointer so thread_id-keyed history accumulates across turns.
const checkpointer = new MemorySaver();

// ─────────────────────────────────────────────────────────────────────────────
// Inner subagent: ResearchAgent
// ─────────────────────────────────────────────────────────────────────────────
const searchTool = tool(
  async ({ query }) =>
    `Search results for '${query}': (mock) This would query a real search API.`,
  {
    name: "search",
    description: "Search for information. Returns mock results for demo purposes.",
    schema: z.object({ query: z.string() }),
  }
);

const getWeatherTool = tool(
  async ({ city }) => {
    const data = {
      "new york": "72°F, Sunny",
      london: "58°F, Cloudy",
      tokyo: "68°F, Clear",
      paris: "65°F, Partly Cloudy",
    };
    return data[city.toLowerCase()] ?? `Weather data not available for ${city}`;
  },
  {
    name: "get_weather",
    description: "Get the current weather for a city.",
    schema: z.object({ city: z.string() }),
  }
);

const researchAgent = createReactAgent({
  llm: model,
  tools: [searchTool, getWeatherTool],
  prompt:
    "You are a research specialist. Use the search and weather tools to gather information. Return a concise factual summary.",
  name: "ResearchAgent",
  checkpointer,
});

// ─────────────────────────────────────────────────────────────────────────────
// Outer orchestrator: calculator + delegate_to_research
// ─────────────────────────────────────────────────────────────────────────────
const calculatorTool = tool(
  async ({ expression }) => {
    try {
      // Demo-only. Don't use eval in production.
      const result = Function(`"use strict"; return (${expression})`)();
      return String(result);
    } catch (e) {
      return `Error: ${String(e)}`;
    }
  },
  {
    name: "calculator",
    description: "Evaluate a mathematical expression. Supports basic arithmetic.",
    schema: z.object({ expression: z.string() }),
  }
);

const delegateToResearchTool = tool(
  async ({ researchQuestion }) => {
    // Invoking the inner graph triggers a NESTED invoke_agent span. Because
    // `tool()` wraps us in runWithConfig, the inner invoke picks up the
    // tool's callback chain — so the subagent's invoke_agent span shares
    // the orchestrator's trace_id, which is what makes parent↔subagent
    // linkage work in the UI.
    const subThreadId = `research-${randomUUID()}`;
    const result = await researchAgent.invoke(
      { messages: [{ role: "user", content: researchQuestion }] },
      { configurable: { thread_id: subThreadId } }
    );
    const msgs = result.messages;
    const last = msgs[msgs.length - 1];
    return typeof last.content === "string"
      ? last.content
      : JSON.stringify(last.content);
  },
  {
    name: "delegate_to_research",
    description:
      "Delegate a research/information-gathering question to the ResearchAgent. Use this whenever you need to search for information or look up weather. Pass a specific natural-language question. Returns the agent's findings.",
    schema: z.object({ researchQuestion: z.string() }),
  }
);

const orchestrator = createReactAgent({
  llm: model,
  tools: [calculatorTool, delegateToResearchTool],
  prompt:
    "You are an orchestrator. You have a calculator and can delegate research questions (search, weather) to a specialist agent via delegate_to_research. Plan multi-step answers by combining both.",
  name: "Orchestrator",
  checkpointer,
});

// ─────────────────────────────────────────────────────────────────────────────
// Interactive loop
// ─────────────────────────────────────────────────────────────────────────────
const threadId = `demo-${randomUUID()}`;
const config = { configurable: { thread_id: threadId } };

console.log("--- LangGraph Orchestrator + ResearchAgent Demo (TS) ---");
console.log(`Conversation thread_id: ${threadId}`);
console.log("Type your message (or 'quit' to exit):");
console.log("  Single-agent: 'What is 42 * 17?'");
console.log("  Subagent:     'What's the weather in Tokyo?' (delegates to ResearchAgent)");
console.log(
  "  Both:         'Look up the weather in Tokyo, then compute 150% of that temperature.'\n"
);

const rl = createInterface({ input: process.stdin, output: process.stdout });

const shutdown = async () => {
  console.log("\nFlushing spans and shutting down...");
  rl.close();
  await struct.shutdown();
  process.exit(0);
};
process.on("SIGINT", () => {
  void shutdown();
});

try {
  while (true) {
    let userInput;
    try {
      userInput = (await rl.question("You: ")).trim();
    } catch {
      break;
    }
    if (!userInput) continue;
    if (["quit", "exit", "q"].includes(userInput.toLowerCase())) break;

    try {
      const result = await orchestrator.invoke(
        { messages: [{ role: "user", content: userInput }] },
        config
      );
      const msgs = result.messages;
      const final = msgs[msgs.length - 1];
      const text =
        typeof final.content === "string"
          ? final.content
          : JSON.stringify(final.content);
      console.log(`Agent: ${text}\n`);
    } catch (e) {
      console.log(`Error: ${String(e)}\n`);
    }
  }
} finally {
  await shutdown();
}
