/**
 * Downstream parentage: a span created by the customer's OWN tracer during the
 * provider call (e.g. their HTTP/fetch instrumentation) must nest UNDER our
 * `chat` span, not become a sibling. This requires the harness to run the host
 * call with the chat span active in the ambient context — but guarded, so a
 * hostile ContextManager still can't prevent/duplicate the call (that invariant
 * is covered by context-manager-fault.test.ts).
 *
 * Uses a minimal synchronous stack ContextManager (the call is synchronous in
 * these tests) so `otelContext.active()` actually reflects `with(...)`.
 */
import {
  ROOT_CONTEXT,
  context,
  trace,
  type Context,
  type ContextManager,
} from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  type ReadableSpan,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { StructSDK } from "../../src/core.js";
import {
  _setActivePatchCtxForTest as _setAnthropicCtx,
  _wrapCreateForTest as _wrapAnthropicCreate,
} from "../../src/integrations/anthropic.js";
import {
  _setActivePatchCtxForTest as _setOpenAICtx,
  _wrapCreateForTest as _wrapOpenAICreate,
} from "../../src/integrations/openai.js";
import { findSpan } from "../helpers/span-assertions.js";

class StackContextManager implements ContextManager {
  private stack: Context[] = [ROOT_CONTEXT];
  active(): Context {
    return this.stack[this.stack.length - 1];
  }
  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    ctx: Context,
    fn: F,
    thisArg?: ThisParameterType<F>,
    ...args: A
  ): ReturnType<F> {
    this.stack.push(ctx);
    try {
      return fn.call(thisArg, ...args);
    } finally {
      this.stack.pop();
    }
  }
  bind<T>(_ctx: Context, target: T): T {
    return target;
  }
  enable(): this {
    return this;
  }
  disable(): this {
    this.stack = [ROOT_CONTEXT];
    return this;
  }
}

function parentSpanId(span: ReadableSpan): string | undefined {
  return span.parentSpanContext?.spanId ?? (span as { parentSpanId?: string }).parentSpanId;
}

describe("downstream parentage — provider-internal spans nest under chat", () => {
  let sdk: StructSDK;
  let spanExporter: InMemorySpanExporter;

  beforeEach(() => {
    context.disable();
    context.setGlobalContextManager(new StackContextManager());
    sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", serviceName: "parentage", endpoint: "http://localhost:4318" });
    spanExporter = new InMemorySpanExporter();
    sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
    _setOpenAICtx({ tracer: sdk.getTracer("struct-sdk-openai"), sdk, logger: undefined });
    _setAnthropicCtx({ tracer: sdk.getTracer("struct-sdk-anthropic"), sdk, logger: undefined });
  });
  afterEach(() => {
    _setOpenAICtx(undefined);
    _setAnthropicCtx(undefined);
    context.disable();
  });

  it("openai create(): a child span created during the call parents under chat", async () => {
    const tracer = sdk.getTracer("customer-http");
    const wrapped = _wrapOpenAICreate(((): unknown => {
      // Simulates the customer's own HTTP instrumentation creating a span while
      // the provider request is in flight — it reads otelContext.active().
      const child = tracer.startSpan("provider.http.POST");
      child.end();
      return { output: [], status: "completed" };
    }) as never);
    await Promise.resolve(wrapped.call({}, { model: "m", input: "hi" } as never));

    const chat = findSpan(spanExporter, "chat m")!;
    const child = spanExporter.getFinishedSpans().find((s) => s.name === "provider.http.POST")!;
    expect(parentSpanId(child)).toBe(chat.spanContext().spanId);
  });

  it("anthropic create(): a child span created during the call parents under chat", async () => {
    const tracer = sdk.getTracer("customer-http");
    const wrapped = _wrapAnthropicCreate(((): unknown => {
      const child = tracer.startSpan("provider.http.POST");
      child.end();
      return { content: [], stop_reason: "end_turn", usage: { input_tokens: 1, output_tokens: 1 } };
    }) as never);
    await Promise.resolve(
      wrapped.call({}, { model: "m", messages: [{ role: "user", content: "hi" }] } as never)
    );

    const chat = findSpan(spanExporter, "chat m")!;
    const child = spanExporter.getFinishedSpans().find((s) => s.name === "provider.http.POST")!;
    expect(parentSpanId(child)).toBe(chat.spanContext().spanId);
  });
});
