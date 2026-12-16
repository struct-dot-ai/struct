/**
 * Streaming lifecycle fixes — Task 10 (audit HIGH #1, MED #6, MED #13).
 *
 * Three defects fixed here:
 *   1. `messages.create({stream:true})` returns an APIPromise-like thenable
 *      resolving to a raw event Stream — the old listener/iterator wiring
 *      silently skipped it (no `.on`, no sync asyncIterator) and `finalize`
 *      never ran, leaking the span forever.
 *   2. Aborted MessageStreams recorded OK status because the wrapper only
 *      listened for finalMessage/error/end, and the SDK emits 'abort' then
 *      'end' on abort — 'end' with no result finalizes as OK.
 *   3. A synchronous throw from the original `create`/`stream` call leaked
 *      the span (no try/catch around the original call).
 *
 * Mirrors python `_TracedStreamManager` exactly-once end on every path.
 */
import { SpanStatusCode } from "@opentelemetry/api";
import { describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { wrapCreate, wrapStream } from "../../src/integrations/anthropic.js";
import { setupBoth } from "../helpers/e2e-setup.js";
import { findSpan, findSpans, getAttr } from "../helpers/span-assertions.js";

describe("Anthropic streaming lifecycle — Task 10", () => {
  it("create({stream:true}) ends the chat span when the raw Stream is consumed", async () => {
    const { spanExporter } = await setupBoth();
    const events = [
      {
        type: "message_start",
        message: { id: "m1", model: "claude-x", usage: { input_tokens: 7 } },
      },
      {
        type: "message_delta",
        delta: { stop_reason: "end_turn" },
        usage: { output_tokens: 3 },
      },
      { type: "message_stop" },
    ];
    const rawStream = {
      async *[Symbol.asyncIterator]() {
        yield* events;
      },
    };
    const original = function () {
      return Promise.resolve(rawStream);
    }; // APIPromise-like thenable

    const wrapped = wrapCreate(original as any);
    const stream = await (wrapped.call({}, {
      model: "claude-x",
      stream: true,
    } as any) as Promise<any>);
    for await (const _ of stream) {
      /* consume */
    }
    const spans = findSpans(spanExporter, "chat claude-x");
    expect(spans.length).toBe(1);
    const span = spans[0];
    expect(span.status.code).toBe(SpanStatusCode.OK);
    expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(7);
    expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(3);
  });

  it("aborted MessageStream records error status, not OK", async () => {
    const { spanExporter } = await setupBoth();
    // Fake MessageStream: .on(event, cb) emitter that fires 'abort' then 'end'.
    const listeners: Record<string, Array<(a?: unknown) => void>> = {};
    const fakeStream = {
      on(ev: string, cb: (a?: unknown) => void) {
        (listeners[ev] ??= []).push(cb);
        return this;
      },
    };
    const wrapped = wrapStream((() => fakeStream) as any);
    wrapped.call({}, { model: "claude-x" } as any);
    listeners["abort"]?.forEach((cb) => cb(new Error("Request was aborted")));
    listeners["end"]?.forEach((cb) => cb());
    const span = findSpan(spanExporter, "chat claude-x")!;
    expect(span).toBeDefined();
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
  });

  it("synchronous throw from the original still ends the span (wrapCreate)", async () => {
    const { spanExporter } = await setupBoth();
    const wrapped = wrapCreate((() => {
      throw new Error("boom");
    }) as any);
    expect(() =>
      wrapped.call({}, { model: "claude-x" } as any)
    ).toThrow("boom");
    const span = findSpan(spanExporter, "chat claude-x")!;
    expect(span).toBeDefined();
    expect(span.status.code).toBe(SpanStatusCode.ERROR); // and it IS in the exporter ⇒ it was ended
  });

  it("synchronous throw from the original still ends the span (wrapStream)", async () => {
    const { spanExporter } = await setupBoth();
    const wrapped = wrapStream((() => {
      throw new Error("boom");
    }) as any);
    expect(() =>
      wrapped.call({}, { model: "claude-x" } as any)
    ).toThrow("boom");
    const span = findSpan(spanExporter, "chat claude-x")!;
    expect(span).toBeDefined();
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
  });

  it("thenable rejection from create({stream:true}) still ends the span", async () => {
    const { spanExporter } = await setupBoth();
    const apiErr = new Error("thenable rejected");
    const original = function () {
      return Promise.reject(apiErr);
    };
    const wrapped = wrapCreate(original as any);
    await expect(
      wrapped.call({}, { model: "claude-x", stream: true } as any) as Promise<any>
    ).rejects.toBe(apiErr);
    const span = findSpan(spanExporter, "chat claude-x")!;
    expect(span).toBeDefined();
    expect(span.status.code).toBe(SpanStatusCode.ERROR);
  });

  describe("instrumentRawStream edge paths (thenable -> raw Stream)", () => {
    // Fixture mirroring a real @anthropic-ai/sdk-style raw event Stream: an
    // object whose Symbol.asyncIterator yields SSE-shaped events one at a
    // time, tracking whether early break (return()) or throw() reached the
    // underlying source.
    function makeRawStream(events: unknown[]) {
      let returned = false;
      let thrown: unknown;
      const rawStream = {
        returned: () => returned,
        thrown: () => thrown,
        // `for (const e of events) yield e;` (rather than `yield* events`)
        // so this generator's OWN throw()/return() machinery handles early
        // termination — `yield* <array>` delegates throw()/return() to the
        // array iterator, which doesn't implement `.throw()`, and would
        // throw a spurious "iterator does not provide a 'throw' method"
        // unrelated to the SDK code under test.
        async *[Symbol.asyncIterator]() {
          for (const e of events) {
            yield e;
          }
        },
      };
      // Wrap so we can observe return()/throw() being invoked on the
      // generator without altering its normal completion semantics.
      const originalIterFn = rawStream[Symbol.asyncIterator].bind(rawStream);
      (rawStream as any)[Symbol.asyncIterator] = () => {
        const inner = originalIterFn();
        return {
          next: (...args: unknown[]) => (inner.next as any)(...args),
          return: (v?: unknown) => {
            returned = true;
            return inner.return!(v);
          },
          throw: (e?: unknown) => {
            thrown = e;
            return inner.throw!(e);
          },
        };
      };
      return rawStream;
    }

    const events = [
      {
        type: "message_start",
        message: { id: "m-edge", model: "claude-x", usage: { input_tokens: 11 } },
      },
      {
        type: "message_delta",
        delta: { stop_reason: "end_turn" },
        usage: { output_tokens: 4 },
      },
      { type: "message_stop" },
    ];

    it("early break out of for-await (iterator return()) ends the span exactly once, OK, with partial attrs", async () => {
      const { spanExporter } = await setupBoth();
      const rawStream = makeRawStream(events);
      const original = function () {
        return Promise.resolve(rawStream);
      };
      const wrapped = wrapCreate(original as any);
      const stream = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      // Break after the first event — never reach message_delta/message_stop.
      for await (const ev of stream) {
        expect((ev as { type: string }).type).toBe("message_start");
        break;
      }

      expect(rawStream.returned()).toBe(true);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      const span = spans[0];
      expect(span.status.code).toBe(SpanStatusCode.OK);
      // Only message_start had been accumulated when return() fired — input
      // tokens are known; output tokens defaults to 0 (usage is present but
      // output_tokens was never observed) and stop_reason is absent.
      expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(11);
      expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(0);
      expect(getAttr(span, "gen_ai.response.finish_reasons")).toBeUndefined();
    });

    it("accumulate throwing on a provider-owned value does NOT reject the customer's next()", async () => {
      // A yielded event whose property reads throw — models a provider proxy
      // getter or an unexpected event shape. accumulate() inspects res.value
      // inside the next() FULFILLMENT handler; if that throw is unguarded it
      // turns a successfully yielded item into a rejected next(), breaking the
      // host stream purely because OUR telemetry couldn't parse the event.
      const { spanExporter } = await setupBoth();
      // Yields cleanly (no thenable trap, so inner.next() RESOLVES), but its
      // `type` getter throws when accumulate() inspects it — modeling a
      // provider proxy value / unexpected event shape.
      const hostile: Record<string, unknown> = {};
      Object.defineProperty(hostile, "type", {
        get() {
          throw new Error("hostile event getter");
        },
        enumerable: true,
      });
      const rawStream = {
        async *[Symbol.asyncIterator]() {
          yield hostile;
        },
      };
      const original = function () {
        return Promise.resolve(rawStream);
      };
      const wrapped = wrapCreate(original as any);
      const stream = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      const iterator = stream[Symbol.asyncIterator]();
      // Must RESOLVE with the original item — never reject because accumulate() threw.
      const first = await iterator.next();
      expect(first.done).toBe(false);
      expect(first.value).toBe(hostile);

      // Telemetry degrades gracefully: the span still ends (exactly once).
      await iterator.next().catch(() => undefined); // drive to completion
      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
    });

    it("iterator throw() ends the span with ERROR status exactly once", async () => {
      const { spanExporter } = await setupBoth();
      const rawStream = makeRawStream(events);
      const original = function () {
        return Promise.resolve(rawStream);
      };
      const wrapped = wrapCreate(original as any);
      const stream = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      const iterator = stream[Symbol.asyncIterator]();
      const first = await iterator.next();
      expect(first.done).toBe(false);

      const err = new Error("consumer aborted the stream");
      await expect(iterator.throw!(err)).rejects.toBe(err);
      expect(rawStream.thrown()).toBe(err);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    });

    it("resolved value not iterable ends the span (not leaked) instead of throwing", async () => {
      const { spanExporter } = await setupBoth();
      const notIterable = { foo: "bar" }; // no Symbol.asyncIterator
      const original = function () {
        return Promise.resolve(notIterable);
      };
      const wrapped = wrapCreate(original as any);
      const result = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      // The non-iterable value is still returned to the caller unchanged —
      // instrumentation must never alter what the customer receives.
      expect(result).toBe(notIterable);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });

    it("obtaining Symbol.asyncIterator twice / full re-iteration still produces exactly ONE span", async () => {
      const { spanExporter } = await setupBoth();
      const rawStream = makeRawStream(events);
      const original = function () {
        return Promise.resolve(rawStream);
      };
      const wrapped = wrapCreate(original as any);
      const stream = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      // First full drain via one iterator.
      const firstIter = stream[Symbol.asyncIterator]();
      const seenFirst: unknown[] = [];
      for (
        let res = await firstIter.next();
        !res.done;
        res = await firstIter.next()
      ) {
        seenFirst.push(res.value);
      }
      expect(seenFirst.length).toBe(events.length);

      // Re-obtain Symbol.asyncIterator and iterate again — a defensive-
      // consumer shape (e.g. re-reading a stream-like object) rather than
      // something the SDK needs to correctly replay events for, but it must
      // not create a SECOND chat span.
      const secondIter = stream[Symbol.asyncIterator]();
      for await (const _ of { [Symbol.asyncIterator]: () => secondIter }) {
        /* drain again if the underlying generator yields anything */
      }

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });
  });

  describe("mutation guard: frozen/non-writable Symbol.asyncIterator (review fix)", () => {
    // A resolved stream object that is frozen (or otherwise has a
    // non-writable/non-configurable Symbol.asyncIterator) makes
    // `it[Symbol.asyncIterator] = ...` throw a TypeError in strict mode.
    // Before the fix, that throw happened inside the thenable's onFulfilled
    // callback / synchronously inside wrapStream — turning the customer's
    // SUCCESSFUL request into a rejected promise / thrown call and leaking
    // the span. The fix wraps the mutation in try/catch: on failure, the
    // span is finalized (degrading gracefully) and the untouched object is
    // returned — no Proxy substitution.
    const events = [
      {
        type: "message_start",
        message: { id: "m-frozen", model: "claude-x", usage: { input_tokens: 5 } },
      },
      {
        type: "message_delta",
        delta: { stop_reason: "end_turn" },
        usage: { output_tokens: 2 },
      },
      { type: "message_stop" },
    ];

    it("instrumentRawStream: thenable resolving to a FROZEN iterable — call succeeds, same object returned, iteration untouched, span ends OK", async () => {
      const { spanExporter } = await setupBoth();
      const frozenStream = Object.freeze({
        async *[Symbol.asyncIterator]() {
          yield* events;
        },
      });
      const original = function () {
        return Promise.resolve(frozenStream);
      };
      const wrapped = wrapCreate(original as any);

      const result = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);

      // Same object identity — the failed mutation must not swap in a Proxy
      // or any other wrapper; the customer gets back exactly what the
      // (frozen) stream resolved to.
      expect(result).toBe(frozenStream);

      // Iteration still works, driven entirely by the object's OWN
      // untouched iterator (no instrumentation attached).
      const seen: unknown[] = [];
      for await (const ev of result) {
        seen.push(ev);
      }
      expect(seen).toEqual(events);

      // Telemetry degrades gracefully: the span is still ended (exported,
      // not leaked) with OK status — this was never an error path.
      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });

    it("instrumentSyncIterable (emitter path): FROZEN plain async-iterable — call does not throw synchronously, iterable untouched, span ends OK", async () => {
      const { spanExporter } = await setupBoth();
      const frozenIterable = Object.freeze({
        async *[Symbol.asyncIterator]() {
          yield* events;
        },
      });
      const wrapped = wrapStream((() => frozenIterable) as any);

      let result: unknown;
      expect(() => {
        result = wrapped.call({}, { model: "claude-x" } as any);
      }).not.toThrow();

      expect(result).toBe(frozenIterable);

      const seen: unknown[] = [];
      for await (const ev of result as AsyncIterable<unknown>) {
        seen.push(ev);
      }
      expect(seen).toEqual(events);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });
  });

  describe("raw-stream accumulator — cache token fields (review round 2 fix)", () => {
    // message_start's usage carries cache_read_input_tokens /
    // cache_creation_input_tokens alongside input_tokens — the accumulator
    // used to only capture input/output tokens, so a cached
    // `create({stream:true})` request under-reported gen_ai.usage.input_tokens
    // (missing the cache add-back that setChatResponseAttrs performs) AND
    // omitted both cache attributes, unlike the non-streaming path (which
    // hands the SDK's own parsed `usage` straight to setChatResponseAttrs).
    const cachedEvents = [
      {
        type: "message_start",
        message: {
          id: "m-cache",
          model: "claude-x",
          usage: {
            input_tokens: 7,
            cache_read_input_tokens: 30,
            cache_creation_input_tokens: 5,
          },
        },
      },
      {
        type: "message_delta",
        delta: { stop_reason: "end_turn" },
        usage: { output_tokens: 3 },
      },
      { type: "message_stop" },
    ];

    it("create({stream:true}) raw stream — exported span carries both cache attrs and input-token math matches the non-streaming contract", async () => {
      const { spanExporter } = await setupBoth();
      const rawStream = {
        async *[Symbol.asyncIterator]() {
          yield* cachedEvents;
        },
      };
      const original = function () {
        return Promise.resolve(rawStream);
      };
      const wrapped = wrapCreate(original as any);
      const stream = await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<any>);
      for await (const _ of stream) {
        /* consume */
      }

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      const span = spans[0];
      // Contract matched to setChatResponseAttrs's non-streaming math:
      // reported input_tokens = raw input_tokens + cache_read + cache_creation.
      expect(getAttr(span, "gen_ai.usage.input_tokens")).toBe(7 + 30 + 5);
      expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(3);
      expect(getAttr(span, "gen_ai.usage.cache_read.input_tokens")).toBe(30);
      expect(getAttr(span, "gen_ai.usage.cache_creation.input_tokens")).toBe(5);
    });
  });

  // Resweep round 3 — host-contract + content-completeness fixes on the raw
  // create({stream:true}) path.
  describe("resweep round 3 (S1 identity / S2 abort / S3 ordering / N1 content)", () => {
    const okEvents = [
      {
        type: "message_start",
        message: { id: "m-r3", model: "claude-x", usage: { input_tokens: 9 } },
      },
      { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 2 } },
      { type: "message_stop" },
    ];
    function rawIterable(events: unknown[]) {
      return {
        async *[Symbol.asyncIterator]() {
          for (const e of events) yield e;
        },
      };
    }

    it("S1: returns the ORIGINAL APIPromise (identity + methods preserved), still ends the span", async () => {
      const { spanExporter } = await setupBoth();
      const raw = rawIterable(okEvents);
      // Fake APIPromise: a thenable that ALSO carries SDK methods a native
      // Promise would strip.
      const apiPromise: PromiseLike<unknown> & { withResponse?: () => string } =
        {
          then: (onF: (v: unknown) => unknown) => Promise.resolve(raw).then(onF),
          withResponse: () => "raw+response",
        };
      const wrapped = wrapCreate((() => apiPromise) as any);
      const returned = wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as typeof apiPromise;

      // Identity + method survival — the customer must get Anthropic's object.
      expect(returned).toBe(apiPromise);
      expect(typeof returned.withResponse).toBe("function");
      expect(returned.withResponse!()).toBe("raw+response");

      const stream = (await returned) as AsyncIterable<unknown>;
      for await (const _ of stream) {
        /* consume */
      }
      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });

    it("S1: a rejecting APIPromise does NOT trigger an unhandledRejection from our observer", async () => {
      const { spanExporter } = await setupBoth();
      const seen: unknown[] = [];
      const onUnhandled = (e: unknown) => seen.push(e);
      process.on("unhandledRejection", onUnhandled);
      try {
        const apiErr = new Error("api rejected");
        const apiPromise: PromiseLike<unknown> = {
          then: (_onF: (v: unknown) => unknown, onR?: (e: unknown) => unknown) =>
            Promise.reject(apiErr).then(undefined, onR),
        };
        const wrapped = wrapCreate((() => apiPromise) as any);
        const returned = wrapped.call({}, {
          model: "claude-x",
          stream: true,
        } as any) as PromiseLike<unknown>;
        // Customer handles their own rejection.
        await expect(Promise.resolve(returned)).rejects.toBe(apiErr);
        // Let any microtask-queued unhandled-rejection fire.
        await new Promise((r) => setTimeout(r, 10));
        expect(seen).toHaveLength(0);
        const span = findSpan(spanExporter, "chat claude-x")!;
        expect(span.status.code).toBe(SpanStatusCode.ERROR);
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    });

    it("S2: a raw stream aborted before iteration ends the span (no leak)", async () => {
      const { spanExporter } = await setupBoth();
      const controller = new AbortController();
      const raw = Object.assign(rawIterable(okEvents), { controller });
      const wrapped = wrapCreate((() => Promise.resolve(raw)) as any);
      // Await resolution (instruments + wires the abort hook) but NEVER iterate.
      await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<unknown>);
      controller.abort(new Error("client disconnected"));
      // Let the abort listener run.
      await new Promise((r) => setTimeout(r, 5));
      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    });

    it("S3: iterator return() that REJECTS records ERROR (not OK) and propagates", async () => {
      const { spanExporter } = await setupBoth();
      const cleanupErr = new Error("cleanup failed");
      const raw = {
        [Symbol.asyncIterator]() {
          let i = 0;
          return {
            next: async () =>
              i < okEvents.length
                ? { value: okEvents[i++], done: false }
                : { value: undefined, done: true },
            return: async () => {
              throw cleanupErr;
            },
          } as AsyncIterator<unknown>;
        },
      };
      const wrapped = wrapCreate((() => Promise.resolve(raw)) as any);
      const stream = (await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<unknown>)) as AsyncIterable<unknown>;
      const it = stream[Symbol.asyncIterator]();
      await it.next();
      await expect((it as AsyncIterator<unknown>).return!(undefined)).rejects.toBe(
        cleanupErr
      );
      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.ERROR);
    });

    it("N1: raw stream content (text + tool_use) is reconstructed onto the span", async () => {
      const { spanExporter } = await setupBoth({
        captureContent: ContentCaptureMode.SpanAndEvent,
      });
      const events = [
        {
          type: "message_start",
          message: { id: "m-n1", model: "claude-x", usage: { input_tokens: 5 } },
        },
        { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
        { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hi " } },
        { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "there" } },
        { type: "content_block_stop", index: 0 },
        {
          type: "content_block_start",
          index: 1,
          content_block: { type: "tool_use", id: "toolu_n1", name: "lookup" },
        },
        {
          type: "content_block_delta",
          index: 1,
          delta: { type: "input_json_delta", partial_json: '{"q":' },
        },
        {
          type: "content_block_delta",
          index: 1,
          delta: { type: "input_json_delta", partial_json: '"x"}' },
        },
        { type: "content_block_stop", index: 1 },
        { type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: 6 } },
        { type: "message_stop" },
      ];
      const wrapped = wrapCreate((() => Promise.resolve(rawIterable(events))) as any);
      const stream = (await (wrapped.call({}, {
        model: "claude-x",
        stream: true,
      } as any) as Promise<unknown>)) as AsyncIterable<unknown>;
      for await (const _ of stream) {
        /* consume */
      }
      const span = findSpan(spanExporter, "chat claude-x")!;
      // Content was reconstructed → setChatResponseAttrs's `if (response.content)`
      // block ran: output messages present, finish reason mapped, tool_use
      // captured. (Before N1 the synthesized response had no `content`, so all
      // of this was silently dropped on the create({stream:true}) path.)
      const out = getAttr(span, "gen_ai.output.messages");
      expect(out).toBeDefined();
      expect(String(out)).toContain("toolu_n1");
      expect(String(out)).toContain("there");
      expect(getAttr(span, "gen_ai.usage.output_tokens")).toBe(6);
    });
  });

  describe("review round 4 (F1: observer onFulfilled must never unhandled-reject)", () => {
    it("throwing `controller` getter on the resolved raw stream degrades instead of crashing the host", async () => {
      const { spanExporter } = await setupBoth();
      const seen: unknown[] = [];
      const onUnhandled = (e: unknown) => seen.push(e);
      process.on("unhandledRejection", onUnhandled);
      try {
        const events = [
          {
            type: "message_start",
            message: { id: "m-f1", model: "claude-x", usage: { input_tokens: 4 } },
          },
          { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
          { type: "message_stop" },
        ];
        const raw: Record<PropertyKey, unknown> = {
          async *[Symbol.asyncIterator]() {
            for (const e of events) yield e;
          },
        };
        // A hostile/broken SDK object whose `controller` accessor throws.
        // NOTE (self-audit round 5 correction): this read is now caught by
        // instrumentRawStream's OWN internal try/catch (anthropic.ts
        // ~:603-625, added as part of this same round-4 hardening) — it
        // never actually reaches the outer onFulfilled `try { instrumentRawStream(raw) }
        // catch { finalize(...) }` guard (anthropic.ts ~:547-551). This test
        // is still a valid degradation test for THAT internal guard, but it
        // does NOT exercise the onFulfilled guard — see the "un-mask F1"
        // test below (round 5) for a hostile object whose failure point sits
        // OUTSIDE instrumentRawStream's own try/catch and therefore forces
        // instrumentRawStream itself to throw, only caught by onFulfilled.
        Object.defineProperty(raw, "controller", {
          get() {
            throw new Error("boom: controller getter throws");
          },
        });
        const wrapped = wrapCreate((() => Promise.resolve(raw)) as any);
        const returned = wrapped.call({}, {
          model: "claude-x",
          stream: true,
        } as any) as Promise<unknown>;

        const resolved = await returned;
        // Identity preserved — same raw object handed back to the caller.
        expect(resolved).toBe(raw);

        for await (const _ of resolved as AsyncIterable<unknown>) {
          /* consume */
        }

        // Let any microtask-queued unhandled-rejection fire.
        await new Promise((r) => setTimeout(r, 10));
        expect(seen).toHaveLength(0);

        const spans = findSpans(spanExporter, "chat claude-x");
        expect(spans.length).toBe(1);
        expect(spans[0].status.code).not.toBe(SpanStatusCode.UNSET);
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    });
  });

  describe("self-audit round 5", () => {
    // FIX A (un-mask F1): the round-4 test above throws from a `controller`
    // getter, but that read is caught by instrumentRawStream's OWN internal
    // try/catch (anthropic.ts ~:603-625) before it ever reaches the
    // onFulfilled wrapper's `try { instrumentRawStream(raw) } catch {
    // finalize(...) }` (anthropic.ts ~:547-551). Mutation-verified by the
    // adversarial self-audit: reverting the onFulfilled try/catch left that
    // test GREEN — it wasn't actually locking the fix it claimed to.
    //
    // A `Symbol.asyncIterator` getter that throws on READ fires at
    // anthropic.ts ~:580 (`typeof it[Symbol.asyncIterator] !== "function"`)
    // and ~:633 (`it[Symbol.asyncIterator]!.bind(it)`) — BOTH outside any
    // try/catch inside instrumentRawStream — so instrumentRawStream itself
    // throws, and only the outer onFulfilled guard can catch it. This test
    // exercises THAT guard specifically.
    it("F1 un-mask: a Symbol.asyncIterator getter that throws on READ forces instrumentRawStream itself to throw — caught only by the onFulfilled guard", async () => {
      const { spanExporter } = await setupBoth();
      const seen: unknown[] = [];
      const onUnhandled = (e: unknown) => seen.push(e);
      process.on("unhandledRejection", onUnhandled);
      try {
        const raw: Record<PropertyKey, unknown> = {};
        Object.defineProperty(raw, Symbol.asyncIterator, {
          get() {
            throw new Error("boom: Symbol.asyncIterator getter throws");
          },
        });

        const wrapped = wrapCreate((() => Promise.resolve(raw)) as any);
        const returned = wrapped.call({}, {
          model: "claude-x",
          stream: true,
        } as any) as Promise<unknown>;

        const resolved = await returned;
        // Identity preserved — same raw object handed back to the caller
        // (we can't iterate it — its own asyncIterator is genuinely broken,
        // that's the customer's own object being hostile, not our concern
        // here — only that OUR resolution-time instrumentation didn't crash
        // the host on a successful request).
        expect(resolved).toBe(raw);

        // Let any microtask-queued unhandled-rejection fire.
        await new Promise((r) => setTimeout(r, 10));
        expect(seen).toHaveLength(0);

        const spans = findSpans(spanExporter, "chat claude-x");
        expect(spans.length).toBe(1);
        expect(spans[0].status.code).toBe(SpanStatusCode.OK);
      } finally {
        process.off("unhandledRejection", onUnhandled);
      }
    });

    // FIX E: the SYNCHRONOUS branch-dispatch region in wrapStream (reading
    // `ee.on`/`.then`/`Symbol.asyncIterator`, registering `.on(...)`
    // listeners) runs on the success path of the customer's `.stream()`
    // call and was unguarded — only the async observer callbacks it installs
    // were hardened in round 4. A hostile stream whose `.on` accessor throws
    // must not throw synchronously out of `.stream()`.
    it("hostile stream whose `.on` is a throwing getter does not crash the host; span finalized OK, original object returned", async () => {
      const { spanExporter } = await setupBoth();
      const hostileStream: Record<PropertyKey, unknown> = {};
      Object.defineProperty(hostileStream, "on", {
        get() {
          throw new Error("boom: .on getter throws");
        },
      });

      const wrapped = wrapStream((() => hostileStream) as any);
      let thrown: unknown;
      let returned: unknown;
      try {
        returned = wrapped.call({}, { model: "claude-x" } as any);
      } catch (e) {
        thrown = e;
      }

      expect(thrown).toBeUndefined();
      expect(returned).toBe(hostileStream);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });
  });

  // Review round 6 (F2): the SYNCHRONOUS `.then` PROPERTY READ + observer
  // REGISTRATION on wrapCreate's non-streaming success path (anthropic.ts
  // `wrappedCreate`, the "Observe the SDK's own return value" block) was
  // unguarded — a hostile thenable (a `.then` accessor that throws on read,
  // or a `.then` function that throws synchronously when invoked) turned a
  // SUCCESSFUL `create()` call into a synchronous exception thrown out of
  // `wrappedCreate`. This is a sibling of the round-4/round-5 host-crash
  // class (frozen/hostile host object on a success path), just on the plain
  // `create()` return value rather than the streaming dispatch region.
  describe("review round 6 (F2: wrapCreate .then read/invoke guard)", () => {
    it("return value whose `.then` is a throwing getter does not crash the host; span ends OK, original object returned unchanged", async () => {
      const { spanExporter } = await setupBoth();
      const hostileResult: Record<PropertyKey, unknown> = {};
      Object.defineProperty(hostileResult, "then", {
        get() {
          throw new Error("boom: .then getter throws");
        },
      });

      const wrapped = wrapCreate((() => hostileResult) as any);
      let thrown: unknown;
      let returned: unknown;
      try {
        returned = wrapped.call({}, { model: "claude-x" } as any);
      } catch (e) {
        thrown = e;
      }

      expect(thrown).toBeUndefined();
      expect(returned).toBe(hostileResult);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });

    it("return value whose `.then` throws synchronously when invoked does not crash the host; span ends OK, original object returned unchanged", async () => {
      const { spanExporter } = await setupBoth();
      const hostileResult = {
        then() {
          throw new Error("boom: .then() throws when invoked");
        },
      };

      const wrapped = wrapCreate((() => hostileResult) as any);
      let thrown: unknown;
      let returned: unknown;
      try {
        returned = wrapped.call({}, { model: "claude-x" } as any);
      } catch (e) {
        thrown = e;
      }

      expect(thrown).toBeUndefined();
      expect(returned).toBe(hostileResult);

      const spans = findSpans(spanExporter, "chat claude-x");
      expect(spans.length).toBe(1);
      expect(spans[0].status.code).toBe(SpanStatusCode.OK);
    });
  });
});
