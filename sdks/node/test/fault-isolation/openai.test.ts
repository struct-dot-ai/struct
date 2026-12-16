import { type Tracer } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  StructSDK,
  firstFailureLogged,
  type InternalLogger,
} from "../../src/core.js";
import {
  _PatchContextForTest,
  _setActivePatchCtxForTest,
  _wrapCreateForTest,
} from "../../src/integrations/openai.js";
import { ThrowingSpan, makeThrowingTracer } from "../helpers/fault-helpers.js";

function makeCapturingLogger(): { logger: InternalLogger; calls: { level: string; msg: string }[] } {
  const calls: { level: string; msg: string }[] = [];
  const logger: InternalLogger = {
    info: (msg) => calls.push({ level: "info", msg }),
    warn: (msg) => calls.push({ level: "warn", msg }),
    debug: (msg) => calls.push({ level: "debug", msg }),
  };
  return { logger, calls };
}

function buildHarness(tracer?: Tracer) {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "oai-fault", endpoint: "http://localhost:4318" });
  sdk.addSpanProcessor(new SimpleSpanProcessor(new InMemorySpanExporter()));
  const { logger, calls } = makeCapturingLogger();
  Object.defineProperty(sdk, "_internalLogger", { value: logger, writable: true, configurable: true });
  const patchCtx: _PatchContextForTest = {
    tracer: tracer ?? sdk.getTracer("struct-sdk-openai"),
    sdk,
    logger: undefined,
  };
  _setActivePatchCtxForTest(patchCtx);
  return { sdk, calls, patchCtx };
}

describe("OpenAI wrapCreate — fault isolation", () => {
  beforeEach(() => {
    _setActivePatchCtxForTest(undefined);
    firstFailureLogged.clear();
  });
  afterEach(() => {
    _setActivePatchCtxForTest(undefined);
    firstFailureLogged.clear();
  });

  it("pre-call set_request_attrs throws — user call still returns the response", async () => {
    const h = buildHarness();
    const throwing = makeThrowingTracer(h.patchCtx.tracer, (r) => new ThrowingSpan(r, "setAttribute"));
    _setActivePatchCtxForTest({ ...h.patchCtx, tracer: throwing });
    const expected = { output: [] };
    const wrapped = _wrapCreateForTest((() => expected) as never);
    const result = await Promise.resolve(wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never));
    expect(result).toBe(expected);
    expect(h.calls.some((c) => c.level === "warn" && c.msg.includes("openai.create.set_request_attrs"))).toBe(true);
  });

  it("post-call: a response whose usage getter throws does NOT replace the result (async original)", async () => {
    const h = buildHarness();
    const expected: Record<string, unknown> = { id: "resp_x", model: "gpt-5.5", status: "completed", output: [] };
    Object.defineProperty(expected, "usage", { get() { throw new Error("usage boom"); }, enumerable: true });
    const wrapped = _wrapCreateForTest((() => Promise.resolve(expected)) as never);
    const result = await (wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never) as Promise<unknown>);
    expect(result).toBe(expected);
    expect(h.calls.some((c) => c.level === "warn" && c.msg.includes("openai.create.set_response_attrs"))).toBe(true);
  });

  it("tracer.startSpan throws — falls through to the original (no span)", async () => {
    const h = buildHarness();
    const boom: Tracer = {
      startSpan() { throw new Error("start boom"); },
      startActiveSpan: (() => { throw new Error("start boom"); }) as Tracer["startActiveSpan"],
    };
    _setActivePatchCtxForTest({ ...h.patchCtx, tracer: boom });
    const expected = { output: [] };
    let called = false;
    const wrapped = _wrapCreateForTest((() => { called = true; return expected; }) as never);
    const result = await Promise.resolve(wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never));
    expect(result).toBe(expected);
    expect(called).toBe(true);
    expect(h.calls.some((c) => c.level === "warn" && c.msg.includes("openai.create.start_span"))).toBe(true);
  });

  it("user API error (rejected promise) propagates the same Error instance", async () => {
    buildHarness();
    const apiErr = new Error("api dead");
    const wrapped = _wrapCreateForTest((() => Promise.reject(apiErr)) as never);
    let caught: unknown;
    try {
      await (wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never) as Promise<unknown>);
    } catch (e) {
      caught = e;
    }
    expect(caught).toBe(apiErr);
  });

  it("no unhandled rejections when telemetry fails repeatedly", async () => {
    const h = buildHarness();
    const throwing = makeThrowingTracer(h.patchCtx.tracer, (r) => new ThrowingSpan(r, "setAttribute"));
    _setActivePatchCtxForTest({ ...h.patchCtx, tracer: throwing });
    const unhandled: unknown[] = [];
    const onU = (r: unknown) => unhandled.push(r);
    process.on("unhandledRejection", onU);
    try {
      const ok = { output: [] };
      const apiErr = new Error("api dead");
      const wOk = _wrapCreateForTest((() => Promise.resolve(ok)) as never);
      const wErr = _wrapCreateForTest((() => Promise.reject(apiErr)) as never);
      for (let i = 0; i < 5; i++) {
        expect(await (wOk.call({}, { model: "gpt-5.5", input: "hi" } as never) as Promise<unknown>)).toBe(ok);
        let c: unknown;
        try { await (wErr.call({}, { model: "gpt-5.5", input: "hi" } as never) as Promise<unknown>); } catch (e) { c = e; }
        expect(c).toBe(apiErr);
      }
      await new Promise<void>((res) => setImmediate(res));
    } finally {
      process.off("unhandledRejection", onU);
    }
    expect(unhandled).toEqual([]);
  });
});
