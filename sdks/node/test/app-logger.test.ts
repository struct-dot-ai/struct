/**
 * An app's own logger can throw: it needs the current request and there is none, it's closed, or it
 * can't write an object that refers to itself. Struct has to start, send and stop all the same, and
 * the app still gets such an error everywhere else.
 */
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { diag, DiagLogLevel, type SpanOptions } from "@opentelemetry/api";
import type { AnyValue } from "@opentelemetry/api-logs";
import { HttpInstrumentation } from "@opentelemetry/instrumentation-http";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import {
  BasicTracerProvider,
  BatchSpanProcessor,
  InMemorySpanExporter,
  ParentBasedSampler,
  SamplingDecision,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import { getGlobalState } from "../src/global-state.js";
import { RUNTIME_SYMBOL, type ObservationsRuntime } from "../src/observations/runtime/runtime.js";
import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../src/otel-factories.js";
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";
import { cleanupHarness, ENVIRONMENT, fakeApi, SERVICE } from "./observations/runtime-harness.js";

const LOGGER_FAILED = new Error("the app's logger failed");
const throws = (): never => {
  throw LOGGER_FAILED;
};
const rejects = () => Promise.reject(LOGGER_FAILED);
const FAILURES = [["throws", throws], ["rejects", rejects]] as const;
/** Long enough for Node to report a rejected promise that nobody handles. */
const settled = () => new Promise((resolve) => setTimeout(resolve, 10));

let sink: OtlpSink;
let stops: Array<() => Promise<unknown>>;
let loggerFails = false;
const unhandled = vi.fn();

beforeEach(async () => {
  sink = await OtlpSink.start();
  stops = [];
  vi.spyOn(console, "warn").mockImplementation(() => undefined);
  process.on("unhandledRejection", unhandled);
});

afterAll(cleanupHarness);

afterEach(async () => {
  await Promise.all(stops.map((stop) => stop()));
  loggerFails = false;
  diag.disable();
  await sink.close();
  process.off("unhandledRejection", unhandled);
  unhandled.mockClear();
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
  vi.unstubAllGlobals();
});

/** An app's logger for OpenTelemetry's messages that fails on each. Gives what it was told. */
function failingLogger(level: DiagLogLevel, fail: () => unknown = throws): string[] {
  const told: string[] = [];
  loggerFails = false;
  const log = (...args: unknown[]): unknown => {
    if (!loggerFails) return;
    told.push(args.join(" "));
    return fail();
  };
  diag.setLogger({ error: log, warn: log, info: log, debug: log, verbose: log }, { logLevel: level, suppressOverrideMessage: true });
  loggerFails = true;
  return told;
}

const names = {
  traces: () => sink.to("/v1/traces").flatMap((request) => itemsOf(decodeTraces(request.body))).map((span) => span.name),
  logs: () => sink.to("/v1/logs").flatMap((request) => itemsOf(decodeLogs(request.body))).map((log) => log.body),
  metrics: () => sink.to("/v1/metrics").flatMap((request) => itemsOf(decodeMetrics(request.body))).map((metric) => metric.name),
};

function structInit(sdk = new StructSDK()) {
  sdk.init({ ingestKey: "pk-test", endpoint: sink.endpoint, serviceName: "app", observations: false, instrumentations: {} });
  stops.push(() => sdk.shutdown(500));
  return {
    span: (name: string, options?: SpanOptions) => sdk.getTracer().startSpan(name, options).end(),
    log: (body: AnyValue) => sdk.getLogger().emit({ body }),
    flush: () => sdk.flush(),
    stop: () => sdk.shutdown(),
    sendsAtOnce: 10,
  };
}

function appProviders() {
  const target = { ingestKey: "pk-test", endpoint: sink.endpoint };
  const traces = new BasicTracerProvider({ spanProcessors: [structSpanProcessor(target)] });
  const logs = new LoggerProvider({ processors: [structLogRecordProcessor(target)] });
  stops.push(() => traces.shutdown(), () => logs.shutdown());
  return {
    span: (name: string, options?: SpanOptions) => traces.getTracer("app").startSpan(name, options).end(),
    log: (body: AnyValue) => logs.getLogger("app").emit({ body }),
    flush: () => Promise.all([traces.forceFlush(), logs.forceFlush()]),
    stop: () => Promise.all([traces.shutdown(), logs.shutdown()]),
    sendsAtOnce: 1,
  };
}

function appMetrics() {
  const provider = new MeterProvider({ readers: [structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint })] });
  stops.push(() => provider.shutdown());
  return { meter: provider.getMeter("app"), flush: () => provider.forceFlush() };
}

describe.each([
  ["struct.init()", structInit],
  ["the app's own providers", appProviders],
])("an OpenTelemetry logger that throws, with %s", (_, setUp) => {
  it("doesn't stop later spans once the queue was full", async () => {
    const told = failingLogger(DiagLogLevel.WARN);
    const { span, flush } = setUp();
    for (let i = 0; i < 10_200; i++) span("burst");
    await sink.waitFor("/v1/traces", 2);
    span("later");
    await flush();
    expect(names.traces()).toContain("later");
    expect(told).toEqual([expect.stringMatching(/^Dropped \d+ spans/)]);
  });

  it("doesn't stop later spans once the server answered with warnings", async () => {
    failingLogger(DiagLogLevel.WARN);
    sink.setThen("partial");
    const { span, flush } = setUp();
    for (let i = 1; i <= 12; i++) {
      span(`answer ${i}`);
      void flush();
      await sink.waitFor("/v1/traces", i, 2_000);
    }
  });

  it.each(FAILURES)("doesn't stop later spans when it %s and is registered while sends wait for answers", async (_, fail) => {
    const answers = Array.from({ length: 10 }, () => sink.hold("/v1/traces"));
    sink.setThen("partial");
    const { span, flush, sendsAtOnce } = setUp();
    for (let i = 1; i <= 10; i++) {
      span(`early ${i}`);
      void flush();
    }
    await sink.waitFor("/v1/traces", sendsAtOnce);
    const told = failingLogger(DiagLogLevel.WARN, fail);
    await expect((async () => diag.warn("from the app"))()).rejects.toThrow(LOGGER_FAILED);
    for (const answer of answers) answer();
    await vi.waitFor(() => expect(told.length).toBeGreaterThan(sendsAtOnce));
    span("later");
    await flush();
    await settled();
    expect(names.traces()).toContain("later");
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("doesn't stop anything when it gets debug messages", async () => {
    failingLogger(DiagLogLevel.ALL);
    const { span, log, flush } = setUp();
    span("work");
    log("done");
    await flush();
    expect(names.traces()).toEqual(["work"]);
    expect(names.logs()).toEqual(["done"]);
  });

  it("doesn't stop a retry", async () => {
    failingLogger(DiagLogLevel.ALL);
    sink.setThen("503:0");
    const { span, flush } = setUp();
    span("work");
    void flush();
    await sink.waitFor("/v1/traces", 1);
    sink.setThen("ok");
    await sink.waitFor("/v1/traces", 2, 2_000);
  });

  it("doesn't leave a rejected promise when a batch can't be encoded", async () => {
    const told = failingLogger(DiagLogLevel.ERROR, rejects);
    const circular: { self?: AnyValue } = {};
    circular.self = circular;
    const { span, log, flush } = setUp();
    span("work", { links: [{ context: undefined as never }] });
    log(circular);
    await vi.waitFor(() => expect(told).toHaveLength(2), 3_000);
    log(circular);
    await flush();
    await settled();
    expect(told).toHaveLength(3);
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("doesn't leave a rejected promise when it's registered while a refused send waits for its answer", async () => {
    const answer = [sink.hold("/v1/traces"), sink.hold("/v1/logs")];
    sink.setThen("400");
    const { span, log } = setUp();
    span("work");
    log("done");
    await sink.waitFor("/v1/traces", 1);
    await sink.waitFor("/v1/logs", 1);
    const told = failingLogger(DiagLogLevel.ERROR, rejects);
    for (const release of answer) release();
    await vi.waitFor(() => expect(told).toHaveLength(2));
    await settled();
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("doesn't leave a rejected promise when Struct stops", async () => {
    const told = failingLogger(DiagLogLevel.ALL, rejects);
    const { span, stop } = setUp();
    span("work");
    await stop();
    await settled();
    expect(names.traces()).toEqual(["work"]);
    expect(told).toContain("OTLPExportDelegate shutdown started");
    expect(unhandled).not.toHaveBeenCalled();
  });
});

describe("an OpenTelemetry logger that throws", () => {
  it("doesn't stop Struct from starting when an OpenTelemetry setting is wrong", async () => {
    vi.stubEnv("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "many");
    const told = failingLogger(DiagLogLevel.WARN);
    const { span, flush } = structInit();
    span("work");
    await flush();
    expect(names.traces()).toEqual(["work"]);
    expect(told[0]).toContain("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT");
  });

  it("doesn't bring back part of a trace that the app's sampler drops", async () => {
    const exporter = new InMemorySpanExporter();
    const dropsAgents = {
      shouldSample: (_context: unknown, _traceId: string, name: string) => ({
        decision: name.startsWith("invoke_agent") ? SamplingDecision.NOT_RECORD : SamplingDecision.RECORD_AND_SAMPLED,
      }),
    };
    const tracerProvider = new BasicTracerProvider({
      sampler: new ParentBasedSampler({ root: dropsAgents }),
      spanProcessors: [new SimpleSpanProcessor(exporter)],
    });
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", serviceName: "app", tracerProvider, observations: false, instrumentations: {} });
    stops.push(() => sdk.shutdown());
    const told = failingLogger(DiagLogLevel.DEBUG);
    await sdk.agent({ name: "triage" }, () => sdk.tool({ name: "search" }, () => "found"));
    expect(exporter.getFinishedSpans().map((span) => span.name)).toEqual([]);
    expect(told[0]).toContain("Recording is off");
  });

  it.each(["a flush", "the timer"])("doesn't stop the app's other metrics when a gauge fails before %s", async (when) => {
    const { setInterval } = globalThis;
    vi.spyOn(globalThis, "setInterval").mockImplementation(((run: () => void, ms: number) => setInterval(run, ms / 600)) as never);
    const { meter, flush } = appMetrics();
    const told = failingLogger(DiagLogLevel.ERROR);
    meter.createCounter("orders").add(1);
    meter.createObservableGauge("queue").addCallback(throws);
    if (when === "a flush") await flush();
    else await sink.waitFor("/v1/metrics", 1, 2_000);
    expect(names.metrics()).toContain("orders");
    expect(told[0]).toContain("metrics collection errors");
  });

  it("doesn't leave a rejected promise when it's registered before metrics are sent again and refused", async () => {
    const answer = sink.hold("/v1/metrics");
    sink.setThen("503:0");
    const { meter, flush } = appMetrics();
    meter.createCounter("orders").add(1);
    const flushed = flush();
    await sink.waitFor("/v1/metrics", 1);
    sink.setThen("400");
    const told = failingLogger(DiagLogLevel.ERROR, rejects);
    answer();
    await flushed;
    await settled();
    expect(told).toEqual([expect.stringContaining("metrics export failed")]);
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("doesn't stop Observations when the app's HTTP instrumentation uses it", async () => {
    const instrumentation = new HttpInstrumentation({ disableIncomingRequestInstrumentation: true });
    createRequire(import.meta.url)("node:http");
    vi.resetModules();
    const start = await import("../src/observations/runtime/start.js");
    vi.doMock("../src/observations/runtime/load.js", () => ({ loadRuntime: () => start }));
    const { StructSDK } = await import("../src/core.js");
    const api = await fakeApi();
    let messages = 0;
    const told = failingLogger(DiagLogLevel.ALL, () => FAILURES[messages++ % 2]![1]());
    const sdk = new StructSDK();
    try {
      sdk.init({ ingestKey: "sk-test", endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT, instrumentations: {} });
      const { owner } = (globalThis as unknown as Record<symbol, { owner: ObservationsRuntime }>)[RUNTIME_SYMBOL]!;
      await owner.ready;
      await owner.pollNow();
      api.failWith(503);
      await owner.pollNow();
      api.failWith(null);
      api.serve([], []);
      await owner.pollNow();
      await owner.pollNow();
      const configurations = api.requests.map((request) => request.headers["x-struct-base-artifact"]).filter(Boolean);
      expect(new Set(configurations)).toEqual(new Set(["art_1", "art_2"]));
      expect(told).toContainEqual(expect.stringContaining("outgoingRequest"));
      const stopping = performance.now();
      await sdk.shutdown(1_000);
      expect(performance.now() - stopping).toBeLessThan(1_000);
      await settled();
      expect(await api.openConnections()).toBe(0);
      expect(unhandled).not.toHaveBeenCalled();
    } finally {
      loggerFails = false;
      instrumentation.disable();
      await api.close();
    }
  });

  it("doesn't leave a rejected promise when Struct stops twice", async () => {
    const told = failingLogger(DiagLogLevel.WARN, rejects);
    const sdk = new StructSDK();
    structInit(sdk);
    await sdk.shutdown();
    await sdk.shutdown();
    await settled();
    expect(told).toEqual([expect.stringContaining("shutdown may only be called once")]);
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("is reported once, even with two copies of the SDK and a logger for each", async () => {
    delete getGlobalState().loggerFailureLogged;
    for (const copy of ["one copy", "the other"]) {
      vi.resetModules();
      const { StructSDK } = await import("../src/core.js");
      const told = failingLogger(DiagLogLevel.ALL);
      const { span, flush } = structInit(new StructSDK());
      span(copy);
      await flush();
      expect(told).not.toEqual([]);
    }
    expect(names.traces()).toEqual(["one copy", "the other"]);
    expect(vi.mocked(console.warn).mock.calls).toEqual([[expect.stringContaining("OpenTelemetry logger failed"), LOGGER_FAILED]]);
  });

  it("is watched once when it gives the same promise for each message", async () => {
    let fail!: (error: Error) => void;
    const connected = new Promise<void>((_, reject) => (fail = reject));
    const watched = vi.spyOn(connected, "catch");
    const told = failingLogger(DiagLogLevel.ALL, () => connected);
    const { span, flush } = structInit();
    span("work");
    await flush();
    fail(LOGGER_FAILED);
    await settled();
    expect(told.length).toBeGreaterThan(1);
    expect(watched).toHaveBeenCalledTimes(1);
    expect(unhandled).not.toHaveBeenCalled();
  });

  it("still fails outside Struct's work", async () => {
    failingLogger(DiagLogLevel.WARN);
    const { span, flush } = structInit();
    const answer = sink.hold("/v1/traces");
    span("work");
    await sink.waitFor("/v1/traces", 1);
    const flushed = flush();
    answer();
    await flushed;
    expect(() => diag.warn("from the app")).toThrow(LOGGER_FAILED);

    const own = new BasicTracerProvider({
      spanProcessors: [new BatchSpanProcessor(new InMemorySpanExporter(), { maxQueueSize: 1, maxExportBatchSize: 1 })],
    });
    const appSpan = () => own.getTracer("app").startSpan("own").end();
    for (let i = 0; i < 3; i++) appSpan();
    await own.forceFlush();
    expect(appSpan).toThrow(LOGGER_FAILED);
  });
});

describe("a console that fails", () => {
  it.each(FAILURES)("doesn't stop Struct if it %s", async (_, fail) => {
    vi.stubEnv("STRUCT_SDK_LOG", "1");
    vi.stubEnv("STRUCT_SDK_DEBUG", "1");
    vi.resetModules();
    const { StructSDK } = await import("../src/core.js");
    const { StructCallbackHandler } = await import("../src/integrations/langchain-callback.js");
    const { untraced } = await import("../src/untraced.js");
    const told: string[] = [];
    const log = (message: string) => {
      told.push(message.replace("[struct-sdk] ", "").slice(0, 22));
      return fail();
    };
    vi.stubGlobal("console", { ...console, debug: log, error: log, info: log, warn: log });
    sink.setThen("hang");
    const sdk = new StructSDK();
    structInit(sdk);
    sdk.init({ ingestKey: "pk-test", serviceName: "again" });
    new StructSDK().init({ ingestKey: "pk-test", serviceName: "app", endpoint: "no URL" });
    const langchain = new StructCallbackHandler(sdk, sdk.getTracer(), undefined);
    langchain.handleChainStart({ lc: 1, type: "not_implemented", id: [] }, {}, "run", undefined, [], {}, undefined, "triage");
    langchain.handleChainEnd({}, "run");
    const unknownDdTrace = join(tmpdir(), "node_modules", "dd-trace", "index.js");
    const { cache } = createRequire(import.meta.url);
    cache[unknownDdTrace] = { id: unknownDdTrace, exports: {} } as NodeModule;
    expect(untraced(() => "sent")).toBe("sent");
    delete cache[unknownDdTrace];
    await sdk.shutdown(100);
    await settled();
    expect(names.traces()).toEqual(["invoke_agent triage"]);
    expect(told).toEqual([
      "Struct SDK Observation", "Struct SDK initialized", "struct.init() called m", "Struct SDK init failed", "agent-start",
      "dd-trace is loaded, bu", "Struct SDK shutdown ti",
    ]);
    expect(unhandled).not.toHaveBeenCalled();
  });
});
