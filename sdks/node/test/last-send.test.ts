/**
 * How long `struct.shutdown()` goes on sending. It returns at its timeout, and what is left goes on
 * being sent while Struct answers, up to a firm maximum. `register.test.ts` checks the preloads.
 */
import { loggingErrorHandler, setGlobalErrorHandler } from "@opentelemetry/core";
import { afterEach, beforeEach, expect, it } from "vitest";

import { StructSDK } from "../src/core.js";
import { getGlobalState, STRUCT_STATE_KEY } from "../src/global-state.js";
import {
  limitLastSend,
  monotonicNow,
  setLastSendLimitsForTests,
  shutdownSent,
  stopBegan,
  structAnswered,
} from "../src/last-send.js";
import { OtlpSink } from "./helpers/otlp-sink.js";

let sink: OtlpSink;
let failures: unknown[];
beforeEach(async () => {
  sink = await OtlpSink.start();
  failures = [];
  setGlobalErrorHandler((error) => failures.push(error));
});
afterEach(async () => {
  setLastSendLimitsForTests();
  setGlobalErrorHandler(loggingErrorHandler());
  await sink.close();
});

const after = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

/** Shuts down an SDK that has one log waiting, and checks that this returns at its timeout. */
async function stopWithin(timeoutMs: number, alsoWaiting?: (sdk: StructSDK) => void): Promise<void> {
  const sdk = new StructSDK();
  sdk.init({ endpoint: sink.endpoint, ingestKey: "pk-sample", instrumentations: false });
  sdk.getLogger().emit({ body: "parcel" });
  alsoWaiting?.(sdk);
  const startedAt = performance.now();
  await sdk.shutdown(timeoutMs);
  expect(performance.now() - startedAt).toBeLessThan(timeoutMs + 400);
}

it("goes on after its timeout while Struct answers", async () => {
  sink.setThen("ok:0.4");
  await stopWithin(500, (sdk) => sdk.getTracer().startSpan("parcel").end());
  await after(600);
  // The span leaves once the log is answered, and its own answer comes after the timeout.
  expect(sink.requests.map((r) => r.path)).toEqual(["/v1/logs", "/v1/traces"]);
  expect(sink.to("/v1/traces")[0]!.answeredAt).toBeDefined();
  expect(failures).toEqual([]);
});

it("goes on after its timeout when Struct asks for a retry within the silence it allows", async () => {
  sink.setThen("503:1");
  const stopped = stopWithin(300);
  await sink.waitFor("/v1/logs");
  sink.setThen("ok");
  await stopped;
  await sink.waitFor("/v1/logs", 2);
  await after(100);
  expect(sink.requests).toHaveLength(2);
  expect(failures).toEqual([]);
});

it.each(["hang", "trickle", "503:3"])("ends at its timeout when the answer is %s", async (action) => {
  sink.setThen(action);
  await stopWithin(300);
  await after(50);
  expect(failures).toHaveLength(1);
  expect(sink.requests).toHaveLength(1);
});

it("delivers, and still ends at its timeout, when the shared registry is frozen and its properties throw", async () => {
  const holder = globalThis as unknown as Record<symbol, unknown>;
  const registry = getGlobalState();
  const throws = {
    get: () => {
      throw new Error("broken registry");
    },
  };
  const broken = Object.defineProperties({ ...registry }, { answeredAt: throws, shutdownMs: throws });
  holder[STRUCT_STATE_KEY] = Object.freeze(broken);
  try {
    await stopWithin(1_000);
    expect(failures).toEqual([]);
    sink.setThen("hang");
    await stopWithin(300);
    await after(50);
  } finally {
    holder[STRUCT_STATE_KEY] = registry;
  }
  expect(sink.requests).toHaveLength(2);
  expect(failures).toHaveLength(1);
});

it("ends once Struct has fallen silent", async () => {
  setLastSendLimitsForTests({ silenceMs: 1_500 });
  sink.setThen("503:1");
  const stopped = stopWithin(300);
  await sink.waitFor("/v1/logs");
  sink.setThen("hang");
  await stopped;
  await sink.waitFor("/v1/logs", 2);
  expect(failures).toEqual([]);
  await after(800);
  expect(failures).toHaveLength(1);
});

it("ends at its maximum while Struct still answers", async () => {
  setLastSendLimitsForTests({ longestMs: 1_500 });
  sink.setThen("503:1");
  await stopWithin(300);
  await sink.waitFor("/v1/logs", 2);
  expect(failures).toEqual([]);
  await after(800);
  expect(failures).toHaveLength(1);
  await after(500);
  expect(sink.requests).toHaveLength(2);
});

it.each([
  { name: "what struct.shutdown() left of the maximum", limitMs: 100, endsAfter: 400 },
  { name: "its own limit when that is longer", limitMs: 700, endsAfter: 700 },
])("gives a preload $name", async ({ limitMs, endsAfter }) => {
  setLastSendLimitsForTests({ longestMs: 1_000 });
  getGlobalState().shutdownMs = undefined;
  shutdownSent(monotonicNow() - 600);
  structAnswered();
  const startedAt = performance.now();
  await new Promise<void>((resolve) => limitLastSend(resolve, limitMs, true, stopBegan()));
  expect(performance.now() - startedAt).toBeGreaterThan(endsAfter - 20);
  expect(performance.now() - startedAt).toBeLessThan(endsAfter + 200);
});
