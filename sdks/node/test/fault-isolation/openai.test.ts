import { SpanStatusCode, type Tracer } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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

  describe("a promise shaped like the package's, which Struct can't follow", () => {
    const boom = new Error("not a real promise");
    const shaped = (parse: () => unknown, more = {}) => ({
      parse,
      asResponse: () => Promise.resolve({}),
      responsePromise: Promise.resolve({}),
      then: () => { throw boom; },
      ...more,
    });
    /** Makes one call that returns `promise`, lets `app` use it, and returns the status of each span that ended. */
    async function statusesAfter(promise: object, app: (promise: any) => void): Promise<SpanStatusCode[]> {
      const spanExporter = new InMemorySpanExporter();
      buildHarness().sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
      const original = vi.fn(() => ({ promise }));
      const unhandled = vi.fn();
      process.on("unhandledRejection", unhandled);
      try {
        const wrapped = _wrapCreateForTest((() => original().promise) as never);
        const returned = wrapped.call({}, { model: "gpt-5.5", input: "hi" } as never) as object;
        expect(returned === promise).toBe(true);
        app(returned);
        await new Promise<void>((res) => setImmediate(res));
      } finally {
        process.off("unhandledRejection", unhandled);
      }
      expect(original).toHaveBeenCalledTimes(1);
      expect(unhandled).not.toHaveBeenCalled();
      return spanExporter.getFinishedSpans().map((span) => span.status.code);
    }

    describe.each<[string, () => unknown]>([
      ["parse() throws", () => { throw boom; }],
      ["the parsed promise's `then` can't be read", () => ({ get then() { throw boom; } })],
      ["the parsed promise's then() throws", () => ({ then() { throw boom; } })],
      ["the parsed promise calls back and then throws", () => ({
        then(done: (answer: unknown) => void) { done({ id: "resp_x", output: [] }); throw boom; },
      })],
    ])("%s", (_fault, fault) => {
      let results: unknown[] = [];
      const parse = () => {
        results.push(boom);
        return (results[results.length - 1] = fault());
      };
      beforeEach(() => { results = []; });

      it("ends the span once when Struct asks for the answer", async () => {
        expect(await statusesAfter(shaped(parse), () => {})).toEqual([SpanStatusCode.OK]);
        expect(results).toHaveLength(1);
      });

      it("ends the span once when the app asks, and the app gets its own result", async () => {
        const app = (promise: { parse(): unknown }) => {
          let got: unknown;
          try {
            got = promise.parse();
          } catch (error) {
            got = error;
          }
          expect(got === results[0]).toBe(true);
        };
        expect(await statusesAfter(shaped(parse), app)).toEqual([SpanStatusCode.OK]);
        expect(results).toHaveLength(1);
      });
    });

    it("asks for nothing once it can't watch the second promise", async () => {
      const parse = vi.fn(() => Promise.reject(boom));
      const second = Object.freeze(shaped(parse));
      const app = (promise: { _thenUnwrap(): unknown }) => expect(promise._thenUnwrap()).toBe(second);
      expect(await statusesAfter(shaped(parse, { _thenUnwrap: () => second }), app)).toEqual([SpanStatusCode.OK]);
      expect(parse).not.toHaveBeenCalled();
    });
  });
});
