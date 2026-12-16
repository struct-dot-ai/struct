/**
 * Host-fault isolation vs a hostile GLOBAL OTel ContextManager.
 *
 * A customer may install their own global ContextManager (dd-trace, their own
 * OTel SDK). If our instrumentation runs any context operation on the host call
 * path and that manager throws, a SUCCESSFUL provider request must NOT become a
 * thrown telemetry error. This pins the structural invariant: the host call
 * runs exactly once and its result is returned unchanged, no matter what the
 * context manager does.
 *
 * The manager below has a WORKING `active()` (so span creation succeeds) but a
 * THROWING `with()` — precisely the shape that trips an unguarded
 * `otelContext.with(liveCtx, () => original.call(...))` wrapping the host call.
 */
import {
  ROOT_CONTEXT,
  context,
  type Context,
  type ContextManager,
} from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { StructSDK, firstFailureLogged } from "../../src/core.js";
import {
  _setActivePatchCtxForTest as _setAnthropicCtx,
  _wrapCreateForTest as _wrapAnthropicCreate,
  _wrapStreamForTest as _wrapAnthropicStream,
} from "../../src/integrations/anthropic.js";
import {
  _setActivePatchCtxForTest as _setOpenAICtx,
  _wrapCreateForTest as _wrapOpenAICreate,
} from "../../src/integrations/openai.js";
import { MockAnthropicStream } from "../helpers/mock-anthropic.js";

class HostileWithContextManager implements ContextManager {
  active(): Context {
    return ROOT_CONTEXT; // works, so span creation succeeds and we reach `with`
  }
  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    _context: Context,
    _fn: F,
    _thisArg?: ThisParameterType<F>,
    ..._args: A
  ): ReturnType<F> {
    throw new Error("hostile ContextManager.with()");
  }
  bind<T>(_context: Context, target: T): T {
    return target;
  }
  enable(): this {
    return this;
  }
  disable(): this {
    return this;
  }
}

function buildSdk(): StructSDK {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "cm-fault",
    endpoint: "http://localhost:4318",
  });
  sdk.addSpanProcessor(new SimpleSpanProcessor(new InMemorySpanExporter()));
  return sdk;
}

describe("host isolation vs a throwing global ContextManager", () => {
  let sdk: StructSDK;

  beforeEach(() => {
    context.disable(); // clear any prior manager
    context.setGlobalContextManager(new HostileWithContextManager());
    sdk = buildSdk();
    _setOpenAICtx({
      tracer: sdk.getTracer("struct-sdk-openai"),
      sdk,
      logger: sdk.getLogger("o"),
    });
    _setAnthropicCtx({
      tracer: sdk.getTracer("struct-sdk-anthropic"),
      sdk,
      logger: sdk.getLogger("a"),
    });
  });

  afterEach(() => {
    _setOpenAICtx(undefined);
    _setAnthropicCtx(undefined);
    firstFailureLogged.clear();
    context.disable(); // restore the default no-op manager for other files
  });

  it("openai create(): host call runs + result returned unchanged", async () => {
    const sentinel = { id: "resp_ok", output: [], status: "completed" };
    const wrapped = _wrapOpenAICreate((() => Promise.resolve(sentinel)) as never);
    const out = await (wrapped.call({}, {
      model: "gpt-5.5",
      input: "hi",
    } as never) as Promise<unknown>);
    expect(out).toBe(sentinel);
  });

  it("anthropic create(): host call runs + result returned unchanged", async () => {
    const sentinel = {
      id: "msg_ok",
      content: [],
      stop_reason: "end_turn",
      usage: { input_tokens: 1, output_tokens: 1 },
    };
    const wrapped = _wrapAnthropicCreate((() => Promise.resolve(sentinel)) as never);
    const out = await (wrapped.call({}, {
      model: "claude-x",
      messages: [{ role: "user", content: "hi" }],
    } as never) as Promise<unknown>);
    expect(out).toBe(sentinel);
  });

  it("anthropic messages.stream(): host stream returned unchanged", () => {
    const stream = new MockAnthropicStream();
    const wrapped = _wrapAnthropicStream((() => stream) as never);
    const out = wrapped.call({}, {
      model: "claude-x",
      messages: [{ role: "user", content: "hi" }],
    } as never);
    expect(out).toBe(stream);
  });
});

/** A ContextManager whose with() silently SKIPS the callback (returns undefined). */
class OmittingContextManager implements ContextManager {
  active(): Context {
    return ROOT_CONTEXT;
  }
  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    _context: Context,
    _fn: F,
    _thisArg?: ThisParameterType<F>,
    ..._args: A
  ): ReturnType<F> {
    return undefined as ReturnType<F>; // never calls fn
  }
  bind<T>(_context: Context, target: T): T {
    return target;
  }
  enable(): this {
    return this;
  }
  disable(): this {
    return this;
  }
}

/** A ContextManager whose with() calls the callback TWICE. */
class DoubleCallContextManager implements ContextManager {
  active(): Context {
    return ROOT_CONTEXT;
  }
  with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
    _context: Context,
    fn: F,
    thisArg?: ThisParameterType<F>,
    ...args: A
  ): ReturnType<F> {
    fn.call(thisArg, ...args);
    return fn.call(thisArg, ...args);
  }
  bind<T>(_context: Context, target: T): T {
    return target;
  }
  enable(): this {
    return this;
  }
  disable(): this {
    return this;
  }
}

describe("host isolation vs omit/double-callback ContextManagers (exactly-once)", () => {
  let sdk: StructSDK;

  function setupWith(cm: ContextManager): void {
    context.disable();
    context.setGlobalContextManager(cm);
    sdk = buildSdk();
    _setOpenAICtx({ tracer: sdk.getTracer("struct-sdk-openai"), sdk, logger: undefined });
  }

  afterEach(() => {
    _setOpenAICtx(undefined);
    firstFailureLogged.clear();
    context.disable();
  });

  it("with() that skips the callback: host call STILL runs and result is returned", async () => {
    setupWith(new OmittingContextManager());
    let calls = 0;
    const sentinel = { id: "resp_ok", output: [], status: "completed" };
    const wrapped = _wrapOpenAICreate(((): unknown => {
      calls++;
      return Promise.resolve(sentinel);
    }) as never);
    const out = await (wrapped.call({}, { model: "m", input: "hi" } as never) as Promise<unknown>);
    expect(calls).toBe(1);
    expect(out).toBe(sentinel);
  });

  it("with() that calls the callback twice: host call runs EXACTLY ONCE", async () => {
    setupWith(new DoubleCallContextManager());
    let calls = 0;
    const sentinel = { id: "resp_ok", output: [], status: "completed" };
    const wrapped = _wrapOpenAICreate(((): unknown => {
      calls++;
      return Promise.resolve(sentinel);
    }) as never);
    const out = await (wrapped.call({}, { model: "m", input: "hi" } as never) as Promise<unknown>);
    expect(calls).toBe(1);
    expect(out).toBe(sentinel);
  });
});

describe("span-context construction failure does not leak the created span", () => {
  afterEach(() => {
    _setOpenAICtx(undefined);
    firstFailureLogged.clear();
    context.disable();
  });

  it("active() context whose setValue throws: host call runs, created span is ENDED (exported)", async () => {
    // startSpan succeeds against this context, but trace.setSpan(parentCtx, span)
    // calls parentCtx.setValue → throws → the harness must end the span it
    // created before falling through to the uninstrumented call.
    const hostileCtx: Context = {
      getValue: () => undefined,
      setValue: () => {
        throw new Error("hostile Context.setValue");
      },
      deleteValue: () => hostileCtx,
    };
    class HostileActiveContextManager implements ContextManager {
      active(): Context {
        return hostileCtx;
      }
      with<A extends unknown[], F extends (...args: A) => ReturnType<F>>(
        _context: Context,
        fn: F,
        thisArg?: ThisParameterType<F>,
        ...args: A
      ): ReturnType<F> {
        return fn.call(thisArg, ...args);
      }
      bind<T>(_context: Context, target: T): T {
        return target;
      }
      enable(): this {
        return this;
      }
      disable(): this {
        return this;
      }
    }
    context.disable();
    context.setGlobalContextManager(new HostileActiveContextManager());
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", serviceName: "leak", endpoint: "http://localhost:4318" });
    // Probe processor, NOT SimpleSpanProcessor: the exporter path itself calls
    // `suppressTracing(context.active())` → the hostile setValue would kill the
    // export and mask the assertion. onEnd firing is the direct proof the span
    // was ended (no leak); the exporter is irrelevant to the invariant.
    const ended: string[] = [];
    sdk.addSpanProcessor({
      onStart: () => {},
      onEnd: (s) => {
        ended.push(s.name);
      },
      forceFlush: async () => {},
      shutdown: async () => {},
    });
    _setOpenAICtx({ tracer: sdk.getTracer("struct-sdk-openai"), sdk, logger: undefined });

    const sentinel = { id: "resp_ok", output: [], status: "completed" };
    const wrapped = _wrapOpenAICreate((() => Promise.resolve(sentinel)) as never);
    const out = await (wrapped.call({}, { model: "m", input: "hi" } as never) as Promise<unknown>);
    expect(out).toBe(sentinel);
    expect(ended).toEqual(["chat m"]); // created span was ENDED, exactly once
  });
});
