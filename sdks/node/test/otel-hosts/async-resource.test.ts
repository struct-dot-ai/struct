/**
 * A host resource whose async attribute never settles must not hold the app's shutdown.
 * OpenTelemetry's batch processors and periodic reader wait for such attributes
 * outside their export timeouts, and `NodeSDK.shutdown()` has no timeout of its own, so Struct
 * bounds each of its components' `forceFlush()` and `shutdown()`, and once shutdown finishes,
 * its exporters send nothing more, even when the attribute settles later.
 */
import { metrics, trace } from "@opentelemetry/api";
import { logs } from "@opentelemetry/api-logs";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider, PeriodicExportingMetricReader } from "@opentelemetry/sdk-metrics";
import { NodeSDK } from "@opentelemetry/sdk-node";
import { BasicTracerProvider, SamplingDecision, type Sampler } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it, vi } from "vitest";

import { firstFailureLogged } from "../../src/core.js";
import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../../src/index.js";
import { setFlushTimeoutForTests, setPendingResourceLimitForTests } from "../../src/otel-factories.js";
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

const BUDGET_MS = 1_000;

afterEach(() => {
  setFlushTimeoutForTests();
  vi.restoreAllMocks();
  firstFailureLogged.clear();
});

/** A `NodeSDK` whose resource has one async attribute, settled by the returned function. */
function hostWith(sink: OtlpSink): { sdk: NodeSDK; settle: (value: string) => void } {
  let settle!: (value: string) => void;
  const pending = new Promise<string>((resolve) => {
    settle = resolve;
  });
  const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
  const sdk = new NodeSDK({
    resource: resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": pending }),
    autoDetectResources: false,
    instrumentations: [],
    spanProcessors: [structSpanProcessor(options)],
    logRecordProcessors: [structLogRecordProcessor(options)],
    metricReaders: [structMetricReader(options)],
  });
  sdk.start();
  return { sdk, settle };
}

function emit(): void {
  trace.getTracer("checkout").startSpan("GET /orders").end();
  logs.getLogger("checkout").emit({ body: "card declined" });
  metrics.getMeter("checkout").createCounter("orders").add(3);
}

describe("a host resource with an async attribute", () => {
  it("that never settles: flush and shutdown end within the budget, and nothing sends after shutdown", async () => {
    setFlushTimeoutForTests(BUDGET_MS);
    const sink = await OtlpSink.start();
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      const { sdk, settle } = hostWith(sink);
      emit();

      let started = performance.now();
      await (metrics.getMeterProvider() as unknown as { forceFlush(): Promise<void> }).forceFlush();
      expect(performance.now() - started).toBeLessThan(BUDGET_MS + 500);

      started = performance.now();
      await sdk.shutdown();
      expect(performance.now() - started).toBeLessThan(BUDGET_MS * 2 + 500);

      // The attribute settles after shutdown finished: the queued work proceeds, but sends nothing.
      settle("eu-west-1");
      await new Promise((resolve) => setTimeout(resolve, 1_500));
      expect(sink.requests).toEqual([]);
      expect(unhandled).toEqual([]);
      await sink.close();
    } finally {
      process.off("unhandledRejection", onUnhandled);
    }
  }, 15_000);

  it("that settles within the budget: spans, logs and metrics export with it", async () => {
    setFlushTimeoutForTests(BUDGET_MS * 5);
    const sink = await OtlpSink.start();
    let settle!: (value: string) => void;
    const pending = new Promise<string>((resolve) => {
      settle = resolve;
    });
    const resource = resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": pending });
    const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
    // The app's providers, built directly: the first test's NodeSDK holds this process's globals.
    const tracerProvider = new BasicTracerProvider({ resource, spanProcessors: [structSpanProcessor(options)] });
    const loggerProvider = new LoggerProvider({ resource, processors: [structLogRecordProcessor(options)] });
    const meterProvider = new MeterProvider({ resource, readers: [structMetricReader(options)] });
    tracerProvider.getTracer("checkout").startSpan("GET /orders").end();
    loggerProvider.getLogger("checkout").emit({ body: "card declined" });
    meterProvider.getMeter("checkout").createCounter("orders").add(3);

    setTimeout(() => settle("eu-west-1"), 200);
    await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]);

    for (const [path, decode] of [
      ["/v1/traces", decodeTraces],
      ["/v1/logs", decodeLogs],
      ["/v1/metrics", decodeMetrics],
    ] as const) {
      const [request] = await sink.waitFor(path);
      expect(decode(request!.body)[0]!.resource["cloud.region"], path).toBe("eu-west-1");
    }
    await sink.close();
  });

  it("that never settles: held spans plateau at the limit across flushes, and the rest are dropped", async () => {
    setFlushTimeoutForTests(300);
    setPendingResourceLimitForTests(10);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const sink = await OtlpSink.start();
    try {
      let settle!: (value: string) => void;
      const pending = new Promise<string>((resolve) => {
        settle = resolve;
      });
      const resource = resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": pending });
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracerProvider = new BasicTracerProvider({ resource, spanProcessors: [processor] });
      const held = () => (processor as unknown as { pending: { held: number } }).pending.held;

      const tracer = tracerProvider.getTracer("checkout");
      for (let round = 0; round < 3; round += 1) {
        for (let i = 0; i < 20; i += 1) {
          tracer.startSpan(`GET /orders/${round}-${i}`, { attributes: { "order.id": `o-${round}-${i}` } }).end();
        }
        const started = performance.now();
        await tracerProvider.forceFlush();
        expect(performance.now() - started).toBeLessThan(800);
        expect(held()).toBe(10);
      }
      expect(sink.requests).toEqual([]);
      expect(warn.mock.calls.filter((c) => String(c[0]).includes("dropped telemetry"))).toHaveLength(1);

      // Once the resource settles, the ten held spans export, in order, and nothing else.
      settle("eu-west-1");
      await tracerProvider.shutdown();
      const names = (await sink.waitFor("/v1/traces")).flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name);
      expect(names).toEqual(Array.from({ length: 10 }, (_, i) => `GET /orders/0-${i}`));
      expect(held()).toBe(0);
    } finally {
      setPendingResourceLimitForTests();
      await sink.close();
    }
  });

  it("on many providers sharing one processor: held items and held resources both plateau at the limit", async () => {
    setPendingResourceLimitForTests(5);
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const sink = await OtlpSink.start();
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const gate = (processor as unknown as { pending: { held: number; resources: number } }).pending;
      const settlers: Array<(value: string) => void> = [];
      for (let i = 0; i < 8; i += 1) {
        const pending = new Promise<string>((resolve) => settlers.push(resolve));
        const resource = resourceFromAttributes({ "service.name": `svc-${i}`, "cloud.region": pending });
        new BasicTracerProvider({ resource, spanProcessors: [processor] }).getTracer("t").startSpan(`span ${i}`).end();
      }
      expect(gate.held).toBe(5);
      expect(gate.resources).toBe(5);

      // The five admitted resources settle; their spans export in order. The others never do.
      for (const settle of settlers.slice(0, 5)) settle("eu-west-1");
      await processor.forceFlush();
      const names = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name);
      expect(names).toEqual(["span 0", "span 1", "span 2", "span 3", "span 4"]);
      expect(gate.held).toBe(0);
      expect(gate.resources).toBe(0);
      await processor.shutdown();
    } finally {
      setPendingResourceLimitForTests();
      await sink.close();
    }
  });

  it("that settles within the budget: forceFlush alone, without shutdown, exports the held span and log record", async () => {
    const sink = await OtlpSink.start();
    try {
      const settlers: Array<(value: string) => void> = [];
      const resourceFor = () =>
        resourceFromAttributes({
          "service.name": "checkout-api",
          "cloud.region": new Promise<string>((resolve) => settlers.push(resolve)),
        });
      const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
      const tracerProvider = new BasicTracerProvider({ resource: resourceFor(), spanProcessors: [structSpanProcessor(options)] });
      const loggerProvider = new LoggerProvider({ resource: resourceFor(), processors: [structLogRecordProcessor(options)] });
      tracerProvider.getTracer("checkout").startSpan("GET /orders").end();
      loggerProvider.getLogger("checkout").emit({ body: "card declined" });
      setTimeout(() => settlers.forEach((settle) => settle("eu-west-1")), 200);

      await tracerProvider.forceFlush();
      const [traces] = sink.to("/v1/traces");
      expect(itemsOf(decodeTraces(traces!.body)).map((s) => s.name)).toEqual(["GET /orders"]);
      expect(decodeTraces(traces!.body)[0]!.resource["cloud.region"]).toBe("eu-west-1");

      await loggerProvider.forceFlush();
      const [records] = sink.to("/v1/logs");
      expect(itemsOf(decodeLogs(records!.body)).map((r) => r.body)).toEqual(["card declined"]);
      expect(decodeLogs(records!.body)[0]!.resource["cloud.region"]).toBe("eu-west-1");
      await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown()]);
    } finally {
      await sink.close();
    }
  });

  it("that never settles beside one that settles in time: flush exports the settled one's span and log record", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start();
    try {
      const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
      const spans = structSpanProcessor(options);
      const logRecords = structLogRecordProcessor(options);
      let settleB!: (value: string) => void;
      const resourceA = resourceFromAttributes({ "service.name": "svc-a", "cloud.region": new Promise<string>(() => {}) });
      const resourceB = resourceFromAttributes({
        "service.name": "svc-b",
        "cloud.region": new Promise<string>((resolve) => {
          settleB = resolve;
        }),
      });
      for (const [resource, name] of [
        [resourceA, "a"],
        [resourceB, "b"],
      ] as const) {
        new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("t").startSpan(`span ${name}`).end();
        new LoggerProvider({ resource, processors: [logRecords] }).getLogger("t").emit({ body: `record ${name}` });
      }

      const started = performance.now();
      const flushing = Promise.all([spans.forceFlush(), logRecords.forceFlush()]);
      // Settle B after both flushes start. Leave the rest of the deadline for the
      // loopback exports, even when the event loop is busy. A stays pending.
      setImmediate(() => settleB("eu-west-1"));
      await flushing;
      expect(performance.now() - started).toBeLessThan(1_500);
      expect(sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name)).toEqual(["span b"]);
      expect(sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body)).toEqual(["record b"]);
      expect((spans as unknown as { pending: { held: number } }).pending.held).toBe(1);
      expect((logRecords as unknown as { pending: { held: number } }).pending.held).toBe(1);
    } finally {
      await sink.close();
    }
  });

  it("that never settles: flushes overlapping across deadlines keep one underlying flush, and flushing recovers after it settles", async () => {
    setFlushTimeoutForTests(200);
    const sink = await OtlpSink.start();
    const underlying = vi.spyOn(
      PeriodicExportingMetricReader.prototype as unknown as { onForceFlush(): Promise<void> },
      "onForceFlush"
    );
    try {
      let settle!: (value: string) => void;
      const resource = resourceFromAttributes({
        "service.name": "checkout-api",
        "cloud.region": new Promise<string>((resolve) => {
          settle = resolve;
        }),
      });
      const reader = structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const meterProvider = new MeterProvider({ resource, readers: [reader] });
      const orders = meterProvider.getMeter("checkout").createCounter("orders");
      orders.add(3);

      // A flush every 70 ms for about 1.2 s: callers overlap and span several 200 ms deadlines.
      const waits: Array<Promise<number>> = [];
      for (let i = 0; i < 17; i += 1) {
        const started = performance.now();
        waits.push(meterProvider.forceFlush().then(() => performance.now() - started));
        await new Promise((resolve) => setTimeout(resolve, 70));
      }
      for (const took of await Promise.all(waits)) expect(took).toBeLessThan(500);
      expect(underlying).toHaveBeenCalledTimes(1);

      settle("eu-west-1");
      await sink.waitFor("/v1/metrics");
      const flushRunning = () => (reader as unknown as { flights: { running: boolean } }).flights.running;
      while (flushRunning()) await new Promise((resolve) => setTimeout(resolve, 10));
      orders.add(2);
      await meterProvider.forceFlush();
      const values = sink
        .to("/v1/metrics")
        .flatMap((r) => itemsOf(decodeMetrics(r.body)))
        .filter((m) => m.name === "orders")
        .flatMap((m) => m.values);
      expect(values).toEqual([3, 2]);
      await meterProvider.shutdown();
    } finally {
      underlying.mockRestore();
      await sink.close();
    }
  });

  it("that is pending: recording but unsampled spans take no room in the held queue", async () => {
    setPendingResourceLimitForTests(5);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const sink = await OtlpSink.start();
    try {
      let settle!: (value: string) => void;
      const resource = resourceFromAttributes({
        "service.name": "checkout-api",
        "cloud.region": new Promise<string>((resolve) => {
          settle = resolve;
        }),
      });
      let calls = 0;
      const sampler: Sampler = {
        shouldSample: () => ({
          decision: calls++ < 10 ? SamplingDecision.RECORD : SamplingDecision.RECORD_AND_SAMPLED,
        }),
        toString: () => "first ten recorded only",
      };
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracerProvider = new BasicTracerProvider({ resource, sampler, spanProcessors: [processor] });
      const tracer = tracerProvider.getTracer("checkout");
      for (let i = 0; i < 10; i += 1) tracer.startSpan(`recorded ${i}`).end();
      for (let i = 0; i < 3; i += 1) tracer.startSpan(`sampled ${i}`).end();
      expect((processor as unknown as { pending: { held: number } }).pending.held).toBe(3);
      expect(warn.mock.calls.filter((c) => String(c[0]).includes("dropped telemetry"))).toEqual([]);

      settle("eu-west-1");
      await tracerProvider.forceFlush();
      const names = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name);
      expect(names).toEqual(["sampled 0", "sampled 1", "sampled 2"]);
      await tracerProvider.shutdown();
    } finally {
      setPendingResourceLimitForTests();
      await sink.close();
    }
  });

  it("that never settles: repeated metric flushes share one wait, and flushing works once it settles", async () => {
    setFlushTimeoutForTests(300);
    const sink = await OtlpSink.start();
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    const underlying = vi.spyOn(
      PeriodicExportingMetricReader.prototype as unknown as { onForceFlush(): Promise<void> },
      "onForceFlush"
    );
    try {
      let settle!: (value: string) => void;
      const pending = new Promise<string>((resolve) => {
        settle = resolve;
      });
      const resource = resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": pending });
      const reader = structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const meterProvider = new MeterProvider({ resource, readers: [reader] });
      const flushRunning = () => (reader as unknown as { flights: { running: boolean } }).flights.running;
      meterProvider.getMeter("checkout").createCounter("orders").add(3);

      for (let i = 0; i < 5; i += 1) {
        const started = performance.now();
        await meterProvider.forceFlush();
        expect(performance.now() - started).toBeLessThan(800);
      }
      // One underlying flush for all five callers, still waiting on the resource.
      expect(underlying).toHaveBeenCalledTimes(1);
      expect(sink.requests).toEqual([]);

      settle("eu-west-1");
      const [request] = await sink.waitFor("/v1/metrics");
      expect(itemsOf(decodeMetrics(request!.body)).find((m) => m.name === "orders")).toMatchObject({ values: [3] });
      // A flush past its deadline answers later callers at once until it finishes; let it finish.
      while (flushRunning()) await new Promise((resolve) => setTimeout(resolve, 10));
      meterProvider.getMeter("checkout").createCounter("orders").add(2);
      await meterProvider.forceFlush();
      const values = sink
        .to("/v1/metrics")
        .flatMap((r) => itemsOf(decodeMetrics(r.body)))
        .filter((m) => m.name === "orders")
        .flatMap((m) => m.values);
      expect(values).toEqual([3, 2]);

      const started = performance.now();
      await meterProvider.shutdown();
      expect(performance.now() - started).toBeLessThan(800);
      expect(unhandled).toEqual([]);
    } finally {
      underlying.mockRestore();
      process.off("unhandledRejection", onUnhandled);
      await sink.close();
    }
  });
});
