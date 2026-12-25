/**
 * The app's call reaches its AI package with every argument the app gave and no others, whichever
 * path it takes through Struct's wrapper. A newer version of a package may take more than a request
 * and its options, or look at how many arguments it got.
 */
import type { Tracer } from "@opentelemetry/api";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { runWithContext } from "../../src/context.js";
import { StructSDK } from "../../src/core.js";
import * as anthropic from "../../src/integrations/anthropic.js";
import { patchCallbacksCopy, patchStreamCopy } from "../../src/integrations/langchain.js";
import * as openai from "../../src/integrations/openai.js";

type Method = (this: unknown, ...args: any[]) => unknown;

const wrappers: [string, (original: any) => unknown][] = [
  ["Anthropic create()", anthropic.wrapCreate],
  ["Anthropic stream()", anthropic.wrapStream],
  ["OpenAI create()", openai.wrapCreate],
];

const brokenTracer = { startSpan() { throw new Error("no span"); } } as unknown as Tracer;
const unreadable = { get() { throw new Error("unreadable"); } };

let sdk: StructSDK;

/** Struct is on, and records calls through `tracer`. */
function record(tracer: Tracer): void {
  const context = { tracer, sdk, logger: undefined };
  anthropic._setActivePatchCtxForTest(context);
  openai._setActivePatchCtxForTest(context);
}

function switchOff(): void {
  anthropic._setActivePatchCtxForTest(undefined);
  openai._setActivePatchCtxForTest(undefined);
}

beforeEach(() => {
  sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", serviceName: "call-arguments", endpoint: "http://localhost:4318" });
  record(sdk.getTracer("call-arguments"));
});

afterEach(switchOff);

const request = { model: "model-x" };
const paths: [string, { params?: object; run?: (call: () => void) => void }][] = [
  ["an ordinary call", {}],
  ["a streamed call", { params: { ...request, stream: true } }],
  ["a request Struct can't read", { params: Object.defineProperties({}, { model: unreadable, stream: unreadable }) }],
  ["a call LangChain already records", { run: (call) => runWithContext({ suppressGenAi: true }, call) }],
  ["a call whose span can't start", { run: (call) => (record(brokenTracer), call()) }],
  ["a call after Struct is switched off", { run: (call) => (switchOff(), call()) }],
];

describe.each(wrappers)("%s", (_name, wrap) => {
  it.each(paths)("passes on every argument of %s", (_path, { params = request, run = (call) => call() }) => {
    const received: unknown[][] = [];
    const client = {};
    const method = wrap(function (this: unknown, ...args: unknown[]) {
      received.push([this, ...args]);
      return Promise.resolve({});
    }) as Method;

    run(() => {
      method.call(client, params, { timeout: 1 }, "one more");
      method.call(client, params);
    });

    expect(received).toStrictEqual([
      [client, params, { timeout: 1 }, "one more"],
      [client, params],
    ]);
  });
});

it("LangChain's fromAsyncGenerator() passes on every argument", () => {
  const received: unknown[][] = [];
  const IterableReadableStream = {
    fromAsyncGenerator: ((...args) => (received.push(args), {})) as Method,
  };
  patchStreamCopy(sdk, { IterableReadableStream });
  const generator = {};

  IterableReadableStream.fromAsyncGenerator(generator, "one more");
  IterableReadableStream.fromAsyncGenerator(generator);

  expect(received).toStrictEqual([[generator, "one more"], [generator]]);
});

it.each(["handleLLMStart", "handleChatModelStart", "handleChainStart", "handleToolStart", "handleRetrieverStart"])(
  "LangChain's %s() passes on every argument",
  async (name) => {
    const received: unknown[][] = [];
    const run = { runId: "run", handlers: [] };
    class CallbackManager {
      static configure() {}
      [name](...args: unknown[]) {
        received.push([this, ...args]);
        return Promise.resolve(run);
      }
    }
    patchCallbacksCopy(sdk, { CallbackManager });
    const callbacks = new CallbackManager();

    expect(await callbacks[name]!("chain", "input", "one more")).toBe(run);
    expect(await callbacks[name]!("chain")).toBe(run);

    expect(received).toStrictEqual([[callbacks, "chain", "input", "one more"], [callbacks, "chain"]]);
  }
);
