/**
 * `struct.agent({ metadata })` reaches every span started inside it, as in Python.
 *
 * Chat, tool, nested-agent and the host's own spans on Struct's provider carry
 * the enclosing agents' `struct.metadata.*` keys, merged inner-over-outer, so a
 * cost or error query by tenant or purpose needs no TraceId join. Nothing leaks
 * out of the scope or across concurrent runs; nothing rides OTel Baggage.
 */
import Anthropic from "@anthropic-ai/sdk";
import { AsyncLocalStorage } from "node:async_hooks";

import {
  context,
  diag,
  DiagLogLevel,
  propagation,
  ROOT_CONTEXT,
  trace,
  type Attributes,
  type Context,
  type ContextManager,
} from "@opentelemetry/api";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it, vi } from "vitest";

import * as structContext from "../src/context.js";
import { runInFreshContext } from "../src/context.js";
import { MAX_METADATA_KEYS } from "../src/core.js";
import { patch, unpatch } from "../src/integrations/anthropic.js";
import { patchedIntegrations } from "../src/integrations/index.js";
import { clearMocks, mockAnthropicJson, mockAnthropicSse } from "./helpers/anthropic-fixtures.js";
import { ContentCaptureMode } from "../src/content-capture.js";
import { createTestHarness, findSpan } from "./helpers/span-assertions.js";

function metadataOf(span: ReadableSpan | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(span?.attributes ?? {})) {
    if (k.startsWith("struct.metadata.")) out[k.slice("struct.metadata.".length)] = v;
  }
  return out;
}

function child(sdk: ReturnType<typeof createTestHarness>["sdk"], name: string, attributes?: Attributes): void {
  sdk.getTracer("host").startSpan(name, { attributes }).end();
}

describe("agent metadata propagation", () => {
  afterEach(async () => {
    await unpatch();
    clearMocks();
    vi.restoreAllMocks();
  });

  it("chat and tool spans inside an agent carry its metadata", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "investigation", metadata: { tenant_id: "t_demo123", purpose: "answer" } }, async () => {
      child(sdk, "chat claude-opus-5-5");
      await sdk.tool({ name: "lookup" }, async () => "ok");
    });
    const expected = { tenant_id: "t_demo123", purpose: "answer" };
    expect(metadataOf(findSpan(spanExporter, "chat claude-opus-5-5"))).toEqual(expected);
    expect(metadataOf(findSpan(spanExporter, "execute_tool lookup"))).toEqual(expected);
    expect(metadataOf(findSpan(spanExporter, "invoke_agent investigation"))).toEqual(expected);
  });

  it("a streamed Anthropic call's chat span carries the metadata", async () => {
    mockAnthropicSse("chat-streaming.sse");
    const { sdk, spanExporter } = createTestHarness();
    await patch(sdk);
    patchedIntegrations.add("anthropic");
    const client = new Anthropic({ apiKey: "test-key" });
    await sdk.agent({ name: "streamer", metadata: { tenant_id: "t1" } }, async () => {
      const stream = await client.messages.create({
        model: "claude-3-5-sonnet-20241022", max_tokens: 500, stream: true,
        messages: [{ role: "user", content: "hi" }],
      });
      for await (const _ of stream) {
        // drain
      }
    });
    const chat = findSpan(spanExporter, "chat claude-3-5-sonnet-20241022");
    expect(chat?.attributes["gen_ai.usage.output_tokens"]).toBe(5);
    expect(metadataOf(chat)).toEqual({ tenant_id: "t1" });
  });

  it("a nested agent merges over its parent, and its keys do not outlive it", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", metadata: { tenant_id: "t1", run_kind: "main" } }, async () => {
      await sdk.agent({ name: "inner", metadata: { run_kind: "fork", purpose: "team_presence" } }, async () => {
        child(sdk, "chat inner");
      });
      child(sdk, "chat outer");
    });
    const merged = { tenant_id: "t1", run_kind: "fork", purpose: "team_presence" };
    expect(metadataOf(findSpan(spanExporter, "invoke_agent inner"))).toEqual(merged);
    expect(metadataOf(findSpan(spanExporter, "chat inner"))).toEqual(merged);
    expect(metadataOf(findSpan(spanExporter, "chat outer"))).toEqual({ tenant_id: "t1", run_kind: "main" });
  });

  it("nothing outside an agent and nothing leaks after it", async () => {
    const { sdk, spanExporter } = createTestHarness();
    child(sdk, "chat before");
    await sdk.agent({ name: "a", metadata: { tenant_id: "t1" } }, async () => {});
    child(sdk, "chat after");
    expect(metadataOf(findSpan(spanExporter, "chat before"))).toEqual({});
    expect(metadataOf(findSpan(spanExporter, "chat after"))).toEqual({});
  });

  it("an attribute the host sets at start wins", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "a", metadata: { tenant_id: "from-agent" } }, async () => {
      child(sdk, "chat explicit", { "struct.metadata.tenant_id": "explicit" });
    });
    expect(metadataOf(findSpan(spanExporter, "chat explicit"))).toEqual({ tenant_id: "explicit" });
  });

  it("never rides Baggage", async () => {
    const { sdk } = createTestHarness();
    await sdk.agent({ name: "a", metadata: { tenant_id: "t1" } }, async () => {
      expect(propagation.getBaggage(context.active())).toBeUndefined();
    });
  });

  it("concurrent agents keep their own metadata", async () => {
    const { sdk, spanExporter } = createTestHarness();
    let release!: () => void;
    const bothInside = new Promise<void>((r) => (release = r));
    let inside = 0;
    const run = (tenant: string) =>
      sdk.agent({ name: `agent ${tenant}`, metadata: { tenant_id: tenant } }, async () => {
        if (++inside === 2) release();
        await bothInside;
        child(sdk, `chat ${tenant}`);
      });
    await Promise.all([run("a"), run("b")]);
    expect(metadataOf(findSpan(spanExporter, "chat a"))).toEqual({ tenant_id: "a" });
    expect(metadataOf(findSpan(spanExporter, "chat b"))).toEqual({ tenant_id: "b" });
  });

  it("values OTel cannot store are skipped on child spans without diag warnings", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const warnings: unknown[] = [];
    diag.setLogger({ error: () => {}, warn: (m) => warnings.push(m), info: () => {}, debug: () => {}, verbose: () => {} }, DiagLogLevel.WARN);
    try {
      await sdk.agent(
        { name: "a", metadata: { tenant_id: "t1", ids: ["a", "b"], ctx: { a: 1 }, mixed: ["x", 1], none: null } as unknown as Record<string, string> },
        async () => {
          for (let i = 0; i < 3; i++) child(sdk, `chat ${i}`);
        }
      );
    } finally {
      diag.disable();
    }
    expect(metadataOf(findSpan(spanExporter, "chat 2"))).toEqual({ tenant_id: "t1", ids: ["a", "b"] });
    expect(warnings).toEqual([]);
  });

  it("an inner null does not hide the outer value", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", metadata: { purpose: "outer" } }, async () => {
      await sdk.agent({ name: "inner", metadata: { purpose: null } as unknown as Record<string, string> }, async () => {
        child(sdk, "chat inner");
      });
    });
    expect(metadataOf(findSpan(spanExporter, "chat inner"))).toEqual({ purpose: "outer" });
  });

  it("a span started under a Struct parent inherits from it in any async frame", async () => {
    // LangChain's background callbacks can start a span in another request's
    // frame (or none); the explicit parent decides the metadata, not the frame.
    const { sdk, spanExporter } = createTestHarness();
    let agentSpan: ReturnType<typeof structContext.getAgentSpan>;
    await sdk.agent({ name: "owner", metadata: { tenant_id: "owner" } }, async () => {
      agentSpan = structContext.getAgentSpan();
      await sdk.agent({ name: "bystander", metadata: { tenant_id: "bystander" } }, async () => {
        sdk.getTracer("lc").startSpan("chat foreign-frame", {}, trace.setSpan(context.active(), agentSpan!)).end();
      });
      runInFreshContext(() => {
        sdk.getTracer("lc").startSpan("chat no-frame", {}, trace.setSpan(context.active(), agentSpan!)).end();
      });
    });
    expect(metadataOf(findSpan(spanExporter, "chat foreign-frame"))).toEqual({ tenant_id: "owner" });
    expect(metadataOf(findSpan(spanExporter, "chat no-frame"))).toEqual({ tenant_id: "owner" });
  });

  it("caps metadata keys so the SDK's own attributes are never dropped", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const many = Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`k${i}`, "v"]));
    await sdk.agent({ name: "a", metadata: many }, async () => {
      await sdk.tool({ name: "lookup" }, async () => "ok");
    });
    const tool = findSpan(spanExporter, "execute_tool lookup")!;
    expect(Object.keys(metadataOf(tool)).length).toBe(MAX_METADATA_KEYS);
    expect(tool.attributes["gen_ai.operation.name"]).toBe("execute_tool");
    expect(tool.attributes["gen_ai.tool.name"]).toBe("lookup");
  });

  it("a broken metadata read never stops a span", async () => {
    const { sdk, spanExporter } = createTestHarness();
    let spy: ReturnType<typeof vi.spyOn> | undefined;
    await sdk.agent({ name: "a", metadata: { tenant_id: "t1" } }, async () => {
      spy = vi.spyOn(structContext, "getMetadata").mockImplementation(() => {
        throw new Error("telemetry bug");
      });
      child(sdk, "chat survives");
    });
    expect(spy).toHaveBeenCalled(); // the fault really was injected
    expect(findSpan(spanExporter, "chat survives")).toBeDefined();
    expect(metadataOf(findSpan(spanExporter, "chat survives"))).toEqual({}); // only metadata lost
  });
  it("a throwing metadata getter never stops the host callback or the agent span", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const options = { name: "getter" } as { name: string; metadata?: Record<string, string> };
    Object.defineProperty(options, "metadata", { enumerable: true, get() { throw new Error("host getter"); } });
    const result = await sdk.agent(options, async () => {
      child(sdk, "chat getter");
      return "host-result";
    });
    expect(result).toBe("host-result");
    expect(findSpan(spanExporter, "invoke_agent getter")?.ended).toBe(true);
    expect(findSpan(spanExporter, "chat getter")).toBeDefined();
  });

  it("an inner empty array overrides the outer value on children too", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", metadata: { ids: ["outer"] } as unknown as Record<string, string> }, async () => {
      await sdk.agent({ name: "inner", metadata: { ids: [] } as unknown as Record<string, string> }, async () => {
        await sdk.tool({ name: "lookup" }, async () => "ok");
      });
    });
    expect(metadataOf(findSpan(spanExporter, "execute_tool lookup"))).toEqual({ ids: [] });
  });

  it("a caller mutating its metadata array later changes nothing on children", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const ids: unknown[] = ["a"];
    await sdk.agent({ name: "a", metadata: { ids } as unknown as Record<string, string> }, async () => {
      ids.push({ not: "valid" });
      child(sdk, "chat after mutation");
    });
    expect(metadataOf(findSpan(spanExporter, "chat after mutation"))).toEqual({ ids: ["a"] });
  });

  it("a key named __proto__ reaches children", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const metadata = JSON.parse('{"__proto__": "demo"}') as Record<string, string>;
    await sdk.agent({ name: "a", metadata }, async () => {
      child(sdk, "chat proto");
    });
    expect(findSpan(spanExporter, "chat proto")?.attributes["struct.metadata.__proto__"]).toBe("demo");
  });
  it("an agent's own keys and the SDK's fields win over inherited metadata at the limit", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const outer = Object.fromEntries(Array.from({ length: 32 }, (_, i) => [`o${i}`, "v"]));
    const inner = Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`i${i}`, "v"]));
    await sdk.agent({ name: "outer", metadata: outer }, async () => {
      await sdk.agent({ name: "inner", metadata: inner }, async () => {
        await sdk.tool({ name: "lookup" }, async () => "ok");
      });
    });
    const agent = findSpan(spanExporter, "invoke_agent inner")!;
    expect(Object.keys(inner).every((k) => agent.attributes[`struct.metadata.${k}`] === "v")).toBe(true);
    expect(agent.attributes["gen_ai.operation.name"]).toBe("invoke_agent");
    expect(agent.attributes["gen_ai.agent.name"]).toBe("inner");
    const tool = findSpan(spanExporter, "execute_tool lookup")!;
    expect(tool.attributes["gen_ai.operation.name"]).toBe("execute_tool");
    expect(tool.attributes["gen_ai.tool.name"]).toBe("lookup");
  });

  it("a small host attribute limit keeps the SDK's own fields", async () => {
    const previous = process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT;
    process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT = "8";
    try {
      const { sdk, spanExporter } = createTestHarness();
      const many = Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`k${i}`, "v"]));
      await sdk.agent({ name: "a", metadata: many }, async () => {
        await sdk.tool({ name: "lookup" }, async () => "ok");
      });
      const tool = findSpan(spanExporter, "execute_tool lookup")!;
      expect(tool.attributes["gen_ai.operation.name"]).toBe("execute_tool");
      expect(tool.attributes["gen_ai.tool.name"]).toBe("lookup");
      const agent = findSpan(spanExporter, "invoke_agent a")!;
      expect(agent.attributes["gen_ai.operation.name"]).toBe("invoke_agent");
      expect(agent.attributes["gen_ai.agent.name"]).toBe("a");
    } finally {
      if (previous === undefined) delete process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT;
      else process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT = previous;
    }
  });

  it("a Struct parent's start-time metadata override reaches its children", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "a", metadata: { tenant_id: "agent-scope" } }, async () => {
      const parent = sdk.getTracer("x").startSpan("parent", { attributes: { "struct.metadata.tenant_id": "parent-override" } });
      runInFreshContext(() => {
        sdk.getTracer("x").startSpan("chat under override", {}, trace.setSpan(context.active(), parent)).end();
      });
      parent.end();
    });
    expect(findSpan(spanExporter, "parent")?.attributes["struct.metadata.tenant_id"]).toBe("parent-override");
    expect(metadataOf(findSpan(spanExporter, "chat under override"))).toEqual({ tenant_id: "parent-override" });
  });

  it("reads a metadata getter once, so the agent and its children agree", async () => {
    const { sdk, spanExporter } = createTestHarness();
    let reads = 0;
    const options = { name: "once" } as { name: string; metadata?: Record<string, string> };
    Object.defineProperty(options, "metadata", {
      enumerable: true,
      get() {
        reads += 1;
        return { tenant_id: reads <= 1 ? "agent-value" : "child-value" };
      },
    });
    await sdk.agent(options, async () => {
      await sdk.tool({ name: "lookup" }, async () => "ok");
    });
    expect(reads).toBe(1);
    expect(findSpan(spanExporter, "invoke_agent once")?.attributes["struct.metadata.tenant_id"]).toBe("agent-value");
    expect(metadataOf(findSpan(spanExporter, "execute_tool lookup"))).toEqual({ tenant_id: "agent-value" });
  });
  it("200 own keys never displace the agent's required fields", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const many = Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`k${i}`, "v"]));
    await sdk.agent({ name: "big", sessionId: "s-1", metadata: many }, async () => {});
    const agent = findSpan(spanExporter, "invoke_agent big")!;
    expect(agent.attributes["gen_ai.operation.name"]).toBe("invoke_agent");
    expect(agent.attributes["gen_ai.agent.name"]).toBe("big");
    expect(agent.attributes["gen_ai.conversation.id"]).toBe("s-1");
  });

  it("an own key past the agent's attribute limit still overrides for its children", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const many: Record<string, string> = Object.fromEntries(Array.from({ length: 200 }, (_, i) => [`k${i}`, "v"]));
    many.tenant_id = "inner";
    await sdk.agent({ name: "outer", metadata: { tenant_id: "outer" } }, async () => {
      await sdk.agent({ name: "inner", metadata: many }, async () => {
        await sdk.tool({ name: "lookup" }, async () => "ok");
        child(sdk, "host child");
      });
    });
    expect(metadataOf(findSpan(spanExporter, "execute_tool lookup")).tenant_id).toBe("inner");
    expect(metadataOf(findSpan(spanExporter, "host child")).tenant_id).toBe("inner");
  });

  for (const mode of [ContentCaptureMode.EventOnly, ContentCaptureMode.SpanOnly]) {
    it(`a model call keeps its response fields under a reduced limit (${mode})`, async () => {
      const previous = process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT;
      process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT = "48";
      try {
        mockAnthropicJson("chat-basic.json");
        const { sdk, spanExporter } = createTestHarness({ contentCapture: mode });
        await patch(sdk);
        patchedIntegrations.add("anthropic");
        const client = new Anthropic({ apiKey: "test-key" });
        const many = Object.fromEntries(Array.from({ length: 32 }, (_, i) => [`k${i}`, "v"]));
        await sdk.agent({ name: "a", metadata: many }, async () => {
          await client.messages.create({ model: "claude-3-5-sonnet-20241022", max_tokens: 100,
            messages: [{ role: "user", content: "hi" }] });
        });
        const chat = findSpan(spanExporter, "chat claude-3-5-sonnet-20241022")!;
        expect(chat.attributes["gen_ai.response.id"]).toBeDefined();
        expect(chat.attributes["gen_ai.response.model"]).toBeDefined();
        expect(chat.attributes["gen_ai.response.finish_reasons"]).toBeDefined();
        expect(chat.attributes["gen_ai.usage.output_tokens"]).toBeDefined();
        if (mode === ContentCaptureMode.SpanOnly) expect(chat.attributes["gen_ai.output.messages"]).toBeDefined();
      } finally {
        if (previous === undefined) delete process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT;
        else process.env.OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT = previous;
      }
    });
  }

  it("an agent without its own metadata still passes inherited metadata to unparented spans", async () => {
    // A host with a registered context manager, so the agent nests under its span.
    const als = new AsyncLocalStorage<Context>();
    const manager: ContextManager = {
      active: () => als.getStore() ?? ROOT_CONTEXT,
      with: (ctx, fn, thisArg, ...args) => als.run(ctx, () => fn.call(thisArg, ...args)),
      bind: (_ctx, target) => target,
      enable() { return this; },
      disable() { return this; },
    };
    context.setGlobalContextManager(manager);
    const { sdk, spanExporter } = createTestHarness();
    const host = sdk.getTracer("host").startSpan("host", { attributes: { "struct.metadata.tenant_id": "t_demo123" } });
    try {
      await context.with(trace.setSpan(context.active(), host), () =>
        sdk.agent({ name: "plain" }, async () => {
          sdk.getTracer("x").startSpan("chat root", {}, ROOT_CONTEXT).end();
        })
      );
    } finally {
      host.end();
      context.disable();
    }
    expect(metadataOf(findSpan(spanExporter, "invoke_agent plain"))).toEqual({ tenant_id: "t_demo123" });
    expect(metadataOf(findSpan(spanExporter, "chat root"))).toEqual({ tenant_id: "t_demo123" });
  });

  it("an array with an overridden slice is still snapshotted", async () => {
    const { sdk, spanExporter } = createTestHarness();
    const ids = ["a"];
    (ids as unknown as { slice: () => unknown }).slice = () => ids;
    await sdk.agent({ name: "a", metadata: { ids } as unknown as Record<string, string> }, async () => {
      ids.push("b");
      child(sdk, "chat after push");
    });
    expect(metadataOf(findSpan(spanExporter, "chat after push"))).toEqual({ ids: ["a"] });
  });
  it("a span another processor starts while an agent starts still gets metadata", async () => {
    const { sdk, spanExporter } = createTestHarness();
    let started = false;
    sdk.addSpanProcessor({
      onStart(span: { name?: string }) {
        if (!started && span.name === "invoke_agent inner") {
          started = true;
          sdk.getTracer("side").startSpan("side effect").end();
        }
      },
      onEnd() {},
      forceFlush: async () => {},
      shutdown: async () => {},
    } as never);
    await sdk.agent({ name: "outer", metadata: { tenant_id: "t_demo123" } }, async () => {
      await sdk.agent({ name: "inner" }, async () => {});
    });
    expect(metadataOf(findSpan(spanExporter, "side effect"))).toEqual({ tenant_id: "t_demo123" });
  });
});
