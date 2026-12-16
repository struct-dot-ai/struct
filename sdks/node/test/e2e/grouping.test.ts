/**
 * Spawned-by OTel Link semantics — TypeScript parity with
 * sdks/python/tests/test_grouping.py's
 * `TestConversationGroupingModel`.
 *
 * `struct.agent()` grouping model (parity with Python's core):
 *   - nested agent, same/absent explicit session id -> inline (same trace,
 *     zero links)
 *   - nested agent, EXPLICIT different session id, with an enclosing Struct
 *     agent in scope -> break-out: fresh ROOT trace + exactly one Link back
 *     to the enclosing agent span's context (the one deliberate, opt-in re-root)
 *   - top-level agent (no enclosing Struct agent) under a FOREIGN active OTel
 *     span -> PURE NEST: nested under it, same trace, zero links. We honor the
 *     host's ambient context. Cross-conversation grouping
 *     is by gen_ai.conversation.id, not trace parentage. A runtime that
 *     propagates a stale/unwanted span clears it at the SOURCE, not here.
 *   - plain top-level agent with nothing ambient -> root span, zero links
 *
 * The pure-nest case requires REAL OTel context propagation (an
 * AsyncLocalStorage-backed ContextManager) to observe the "active span" —
 * struct-sdk-typescript intentionally does not register one itself (stays
 * neutral in multi-tenant OTel setups; see the comment in `src/core.ts`), so
 * this suite registers one just for that scenario and unconditionally tears
 * it down afterward. This file runs with `fileParallelism: false` (shares a
 * process with every other test file), so leaking a global OTel
 * registration would be a cross-file hazard.
 */
import {
  context as otelContext,
  propagation,
  trace,
} from "@opentelemetry/api";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { describe, expect, it } from "vitest";

import { createTestHarness, findSpan } from "../helpers/span-assertions.js";

/** Compat: OTel SDK 1.x exposes the parent as `.parentSpanId`; 2.x as `.parentSpanContext`. */
function parentSpanIdOf(span: { parentSpanId?: string; parentSpanContext?: { spanId: string } }): string | undefined {
  return span.parentSpanId ?? span.parentSpanContext?.spanId;
}

describe("conversation grouping (break-out link + pure nest)", () => {
  it("nested same explicit session id -> inline, same trace, zero links", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "Y" }, async () => {
      await sdk.agent({ name: "inner", sessionId: "Y" }, async () => {});
    });
    const outer = findSpan(spanExporter, "invoke_agent outer")!;
    const inner = findSpan(spanExporter, "invoke_agent inner")!;

    expect(inner.spanContext().traceId).toBe(outer.spanContext().traceId);
    expect(inner.links).toHaveLength(0);
  });

  it("nested absent session id -> inline, same trace, zero links", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "Y" }, async () => {
      await sdk.agent({ name: "inner" }, async () => {}); // no explicit id
    });
    const outer = findSpan(spanExporter, "invoke_agent outer")!;
    const inner = findSpan(spanExporter, "invoke_agent inner")!;

    expect(inner.spanContext().traceId).toBe(outer.spanContext().traceId);
    expect(inner.links).toHaveLength(0);
  });

  it("nested EXPLICIT different session id -> break-out: new trace root + link to the enclosing agent span", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "outer", sessionId: "Y" }, async () => {
      await sdk.agent({ name: "inner", sessionId: "X" }, async () => {});
    });
    const outer = findSpan(spanExporter, "invoke_agent outer")!;
    const inner = findSpan(spanExporter, "invoke_agent inner")!;

    expect(inner.spanContext().traceId).not.toBe(outer.spanContext().traceId);
    expect(parentSpanIdOf(inner)).toBeUndefined();
    expect(inner.links).toHaveLength(1);
    expect(inner.links[0].context.spanId).toBe(outer.spanContext().spanId);
    expect(inner.links[0].context.traceId).toBe(outer.spanContext().traceId);
  });

  it("top-level agent under a foreign active OTel span -> nests under it (pure nest)", async () => {
    const { sdk, spanExporter } = createTestHarness();

    // Simulate a host app that already has real OTel context propagation
    // wired up (the common case in production Node services) — struct-sdk
    // itself never registers a global ContextManager.
    const registrationProvider = new NodeTracerProvider();
    registrationProvider.register();
    try {
      const foreignTracer = sdk.getTracer("foreign");
      const foreignSpan = foreignTracer.startSpan("foreign_op");
      const foreignCtx = trace.setSpan(otelContext.active(), foreignSpan);

      await otelContext.with(foreignCtx, async () => {
        await sdk.agent({ name: "woke_up", sessionId: "Z" }, async () => {});
      });
      foreignSpan.end();

      const foreign = findSpan(spanExporter, "foreign_op")!;
      const inner = findSpan(spanExporter, "invoke_agent woke_up")!;

      // PURE NEST (Option D): honor the host's ambient span as the parent —
      // same trace, nested, no unilateral foreign-root link. A runtime that
      // propagates an unwanted span clears it at the source, not here.
      expect(inner.spanContext().traceId).toBe(foreign.spanContext().traceId);
      expect(parentSpanIdOf(inner)).toBe(foreign.spanContext().spanId);
      expect(inner.links).toHaveLength(0);
    } finally {
      // Restore clean global OTel state so no other test file in this
      // process observes a registered context manager / tracer provider.
      trace.disable();
      otelContext.disable();
      propagation.disable();
    }
  });

  it("plain top-level agent, nothing ambient -> root span, zero links", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "solo", sessionId: "Z" }, async () => {});
    const solo = findSpan(spanExporter, "invoke_agent solo")!;

    expect(parentSpanIdOf(solo)).toBeUndefined();
    expect(solo.links).toHaveLength(0);
  });
});
