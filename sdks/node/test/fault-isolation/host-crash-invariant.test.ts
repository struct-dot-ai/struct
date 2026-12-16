/**
 * HOST-CRASH-ON-SUCCESS invariant — the generic guarantee.
 *
 * The SDK's #1 rule: instrumentation must NEVER turn a successful host call into
 * a throw/rejection. If the customer's provider/framework call (or the
 * promise/iterator it returns) would have succeeded WITHOUT our SDK, it must
 * still succeed WITH it — same value, same resolution, same yielded items.
 *
 * Unlike the per-helper fault tests (which make OUR telemetry helpers throw via
 * mocks), this suite drives every WRAPPED HOST SURFACE with a maximally HOSTILE
 * host object — throwing property getters, frozen/sealed objects, malformed
 * values — the shapes that produced the three real bugs (langchain
 * wrapIteratorWithSuppression read, anthropic instrumentRawStream accumulate,
 * python configure inject/strip). The hostile object still satisfies the host's
 * own contract (so the HOST accepts it), so any failure here is OURS.
 *
 * Each surface asserts: (1) the customer's call/promise/iterator does NOT
 * throw/reject, and (2) the host's value/items are returned unchanged.
 */
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { StructSDK, firstFailureLogged } from "../../src/core.js";
import {
  _setActivePatchCtxForTest,
  _wrapCreateForTest,
  _wrapStreamForTest,
  type _PatchContextForTest,
} from "../../src/integrations/anthropic.js";
import { _wrapIteratorWithSuppressionForTest } from "../../src/integrations/langchain.js";
import {
  _setActivePatchCtxForTest as _setOpenAICtx,
  _wrapCreateForTest as _wrapOpenAICreate,
} from "../../src/integrations/openai.js";

// ── Hostile-object toolkit ───────────────────────────────────────────────────

/** Attach a throwing getter to specific keys of an otherwise-valid host value.
 *  Any read of one of those keys throws — modeling a provider proxy/lazy field. */
function throwingGetters<T extends object>(obj: T, keys: string[]): T {
  for (const k of keys) {
    Object.defineProperty(obj, k, {
      get() {
        throw new Error(`hostile getter: ${k}`);
      },
      enumerable: true,
      configurable: true,
    });
  }
  return obj;
}

/** A raw SSE-style stream that yields ONE event whose every telemetry-relevant
 *  field getter throws, then completes. Iterates cleanly (the yielded value is
 *  a real object; only field READS throw). */
function hostileEventStream(): AsyncIterable<unknown> & { yielded: unknown } {
  const event = throwingGetters({} as Record<string, unknown>, [
    "type",
    "message",
    "delta",
    "usage",
    "content_block",
    "index",
  ]);
  return {
    yielded: event,
    async *[Symbol.asyncIterator]() {
      yield event;
    },
  };
}

/** A stream object frozen so assigning Symbol.asyncIterator throws in strict mode. */
function frozenStream(events: unknown[]): AsyncIterable<unknown> {
  return Object.freeze({
    async *[Symbol.asyncIterator]() {
      yield* events;
    },
  });
}

/** A MessageStream-like whose `.on`, `.controller`, and `.finalMessage` accessors
 *  throw — the accessors our wrapStream instrumentation probes. Still iterable. */
function hostileMessageStream(events: unknown[]): AsyncIterable<unknown> {
  const base = {
    async *[Symbol.asyncIterator]() {
      yield* events;
    },
  };
  return throwingGetters(base as Record<string, unknown>, [
    "on",
    "controller",
    "finalMessage",
    "abort",
  ]) as AsyncIterable<unknown>;
}

// ── Harness ──────────────────────────────────────────────────────────────────

function buildCtx(): { sdk: StructSDK; ctx: _PatchContextForTest } {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "hci", endpoint: "http://localhost:4318" });
  sdk.addSpanProcessor(new SimpleSpanProcessor(new InMemorySpanExporter()));
  const ctx: _PatchContextForTest = {
    tracer: sdk.getTracer("struct-sdk-anthropic"),
    sdk,
    logger: undefined,
  };
  _setActivePatchCtxForTest(ctx);
  _setOpenAICtx({ tracer: sdk.getTracer("struct-sdk-openai"), sdk, logger: undefined });
  return { sdk, ctx };
}

async function drain(stream: AsyncIterable<unknown>): Promise<unknown[]> {
  const out: unknown[] = [];
  for await (const x of stream) out.push(x);
  return out;
}

describe("host-crash-on-success invariant — hostile host objects across all wrapped surfaces", () => {
  beforeEach(() => buildCtx());
  afterEach(() => {
    _setActivePatchCtxForTest(undefined);
    _setOpenAICtx(undefined);
    firstFailureLogged.clear();
  });

  it("anthropic create() (non-stream): a response with throwing field getters still resolves to the SAME response", async () => {
    const hostileResponse = throwingGetters({} as Record<string, unknown>, [
      "content",
      "usage",
      "stop_reason",
      "id",
      "model",
      "role",
      "type",
    ]);
    const wrapped = _wrapCreateForTest((() => Promise.resolve(hostileResponse)) as never);
    const out = await (wrapped.call({}, { model: "m" } as never) as Promise<unknown>);
    expect(out).toBe(hostileResponse); // identity preserved, no rejection
  });

  it("anthropic create({stream:true}): an event with throwing field getters still yields the SAME item", async () => {
    const src = hostileEventStream();
    const wrapped = _wrapCreateForTest((() => Promise.resolve(src)) as never);
    const stream = (await (wrapped.call({}, { model: "m", stream: true } as never) as Promise<
      AsyncIterable<unknown>
    >)) as AsyncIterable<unknown>;
    const items = await drain(stream);
    expect(items).toEqual([src.yielded]); // the hostile event is delivered unchanged
  });

  it("anthropic messages.stream(): a MessageStream with throwing .on/.controller accessors still iterates", async () => {
    const events = [{ type: "message_stop" }];
    const wrapped = _wrapStreamForTest((() => hostileMessageStream(events)) as never);
    const stream = wrapped.call({}, { model: "m" } as never) as AsyncIterable<unknown>;
    const items = await drain(stream);
    expect(items).toEqual(events);
  });

  it("anthropic create({stream:true}): a FROZEN raw stream still iterates (Symbol.asyncIterator assign must not throw)", async () => {
    const events = [{ type: "message_start", message: { id: "x", model: "m", usage: { input_tokens: 1 } } }, { type: "message_stop" }];
    const wrapped = _wrapCreateForTest((() => Promise.resolve(frozenStream(events))) as never);
    const stream = (await (wrapped.call({}, { model: "m", stream: true } as never) as Promise<
      AsyncIterable<unknown>
    >)) as AsyncIterable<unknown>;
    const items = await drain(stream);
    expect(items).toEqual(events);
  });

  it("langchain suppression shadow: a stream whose Symbol.asyncIterator getter throws is left untouched, no throw", () => {
    const boobyTrapped = {};
    Object.defineProperty(boobyTrapped, Symbol.asyncIterator, {
      get() {
        throw new Error("hostile asyncIterator getter");
      },
      configurable: true,
    });
    expect(() =>
      _wrapIteratorWithSuppressionForTest(boobyTrapped, { suppressGenAi: true })
    ).not.toThrow();
  });

  it("langchain suppression shadow: a FROZEN stream is left untouched and still iterates", async () => {
    const frozen = frozenStream([1, 2, 3]);
    expect(() =>
      _wrapIteratorWithSuppressionForTest(frozen, { suppressGenAi: true })
    ).not.toThrow();
    expect(await drain(frozen)).toEqual([1, 2, 3]);
  });

  it("openai create(): throwing getters on caller-owned PARAMS degrade to one uninstrumented call (request still runs)", async () => {
    // A Proxy / lazy request object whose `stream` or `model` getter throws
    // must not prevent the OpenAI call: preflight reads happen BEFORE
    // instrumentCall and must degrade to exactly one plain original.call.
    for (const brokenKey of ["stream", "model"]) {
      const params = throwingGetters(
        { input: "hi" } as Record<string, unknown>,
        [brokenKey]
      );
      const sentinel = { id: "resp_ok", output: [] };
      let calls = 0;
      let seenParams: unknown;
      const wrapped = _wrapOpenAICreate(function (this: unknown, p: unknown) {
        calls++;
        seenParams = p;
        return Promise.resolve(sentinel);
      } as never);
      const out = await (wrapped.call({}, params as never) as Promise<unknown>);
      expect(out).toBe(sentinel);
      expect(calls).toBe(1); // exactly once
      expect(seenParams).toBe(params); // identical params object, unchanged
    }
  });

  it("anthropic create()/stream(): throwing PARAMS getters degrade to one uninstrumented call", async () => {
    const params = throwingGetters(
      { messages: [] } as Record<string, unknown>,
      ["stream", "model"]
    );
    const sentinel = { id: "msg_ok", content: [] };
    let createCalls = 0;
    const wrappedCreate = _wrapCreateForTest(function (this: unknown, p: unknown) {
      createCalls++;
      expect(p).toBe(params);
      return Promise.resolve(sentinel);
    } as never);
    const out = await (wrappedCreate.call({}, params as never) as Promise<unknown>);
    expect(out).toBe(sentinel);
    expect(createCalls).toBe(1);

    const streamSentinel = { on: undefined };
    let streamCalls = 0;
    const wrappedStream = _wrapStreamForTest(function (this: unknown, p: unknown) {
      streamCalls++;
      expect(p).toBe(params);
      return streamSentinel;
    } as never);
    const sOut = wrappedStream.call({}, params as never);
    expect(sOut).toBe(streamSentinel);
    expect(streamCalls).toBe(1);
  });

  it("openai create(): a response with throwing field getters still resolves to the SAME response", async () => {
    const hostileResponse = throwingGetters({} as Record<string, unknown>, [
      "usage",
      "output",
      "status",
      "id",
      "model",
      "incomplete_details",
    ]);
    const wrapped = _wrapOpenAICreate((() => Promise.resolve(hostileResponse)) as never);
    const out = await (wrapped.call({}, { model: "m", input: "hi" } as never) as Promise<unknown>);
    expect(out).toBe(hostileResponse); // identity preserved, no rejection
  });
});
