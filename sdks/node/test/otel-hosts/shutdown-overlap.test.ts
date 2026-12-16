/**
 * Shutdown waits for a flush already running. OpenTelemetry's batch log processor
 * returns at once from a flush started while another runs, so a shutdown overlapping a flush
 * would close Struct's exporter while that flush still owned unsent batches.
 */
import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { BasicTracerProvider } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it, vi } from "vitest";

import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../../src/index.js";
import { setFlushTimeoutForTests } from "../../src/otel-factories.js";
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

afterEach(() => {
  setFlushTimeoutForTests();
});

/** A resource whose `cloud.region` settles when the returned function runs, or never. */
function pendingResource(service: string): { resource: ReturnType<typeof resourceFromAttributes>; settle: () => void } {
  let settle!: () => void;
  const region = new Promise<string>((resolve) => {
    settle = () => resolve("eu-west-1");
  });
  return { resource: resourceFromAttributes({ "service.name": service, "cloud.region": region }), settle };
}

describe("shutdown with a resource still pending", () => {
  it("of the metric reader, after a flush expired: the counter arrives exactly once before shutdown returns", async () => {
    setFlushTimeoutForTests(300);
    const sink = await OtlpSink.start();
    try {
      const { resource, settle } = pendingResource("checkout-api");
      const meterProvider = new MeterProvider({
        resource,
        readers: [structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint })],
      });
      meterProvider.getMeter("checkout").createCounter("orders").add(3);
      await meterProvider.forceFlush(); // Expires: the resource hasn't settled.
      expect(sink.requests).toEqual([]);

      const started = performance.now();
      const shutdown = meterProvider.shutdown();
      // Settle on the next turn of the pending shutdown. A fixed 200 ms
      // sleep left only 100 ms for serialization and delivery on a busy runner.
      setImmediate(settle);
      await shutdown;
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(800);

      const values = () =>
        sink
          .to("/v1/metrics")
          .flatMap((r) => itemsOf(decodeMetrics(r.body)))
          .filter((m) => m.name === "orders")
          .flatMap((m) => m.values);
      expect(values()).toEqual([3]);
      await new Promise((resolve) => setTimeout(resolve, 1_000));
      expect(values()).toEqual([3]);
      for (const request of sink.requests) expect(request.at * 1000).toBeLessThan(returnedAt);
    } finally {
      await sink.close();
    }
  });

  it("of span and log processors: what settles before the deadline exports once, what never settles stays unsent", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start();
    try {
      const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
      const spans = structSpanProcessor(options);
      const logRecords = structLogRecordProcessor(options);
      const a = pendingResource("svc-a"); // never settles
      const b = pendingResource("svc-b");
      for (const [resource, name] of [
        [a.resource, "a"],
        [b.resource, "b"],
      ] as const) {
        new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("t").startSpan(`span ${name}`).end();
        new LoggerProvider({ resource, processors: [logRecords] }).getLogger("t").emit({ body: `record ${name}` });
      }
      setTimeout(b.settle, 800);

      const started = performance.now();
      await Promise.all([spans.shutdown(), logRecords.shutdown()]);
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(1_500);

      const sent = () => ({
        spans: sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name),
        logs: sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body),
      });
      expect(sent()).toEqual({ spans: ["span b"], logs: ["record b"] });
      await new Promise((resolve) => setTimeout(resolve, 1_500));
      expect(sent()).toEqual({ spans: ["span b"], logs: ["record b"] });
      for (const request of sink.requests) expect(request.at * 1000).toBeLessThan(returnedAt);
    } finally {
      await sink.close();
    }
  });
});

describe("a public metric flush during the reader's shutdown", () => {
  /** A reader on a pending resource, counter +3, and an initial flush that expired. */
  async function expiredReader(sink: OtlpSink) {
    const pending = pendingResource("checkout-api");
    const reader = structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint });
    const meterProvider = new MeterProvider({ resource: pending.resource, readers: [reader] });
    meterProvider.getMeter("checkout").createCounter("orders").add(3);
    await reader.forceFlush(); // expires on the pending resource
    return { reader, settle: pending.settle };
  }
  const orderValues = (sink: OtlpSink) =>
    sink
      .to("/v1/metrics")
      .flatMap((r) => itemsOf(decodeMetrics(r.body)))
      .filter((m) => m.name === "orders")
      .flatMap((m) => m.values);

  it("with a resource that never settles: both finish within the budget, nothing is sent", async () => {
    setFlushTimeoutForTests(300);
    const sink = await OtlpSink.start();
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      const { reader } = await expiredReader(sink);
      const started = performance.now();
      const shutdown = reader.shutdown().then(() => performance.now() - started);
      const flush = reader.forceFlush().then(() => performance.now() - started);
      const [tookShutdown, tookFlush] = await Promise.all([shutdown, flush]);
      expect(tookShutdown).toBeLessThan(800);
      expect(tookFlush).toBeLessThan(800);
      await new Promise((resolve) => setTimeout(resolve, 500));
      expect(sink.requests).toEqual([]);
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
      await sink.close();
    }
  });

  it("with a resource that settles before shutdown's deadline: the counter arrives once before shutdown returns", async () => {
    setFlushTimeoutForTests(300);
    const sink = await OtlpSink.start();
    try {
      const { reader, settle } = await expiredReader(sink);
      setTimeout(settle, 150);
      const shutdown = reader.shutdown();
      const flush = reader.forceFlush();
      await shutdown;
      expect(orderValues(sink)).toEqual([3]);
      await flush;
      await new Promise((resolve) => setTimeout(resolve, 500));
      expect(orderValues(sink)).toEqual([3]);
    } finally {
      await sink.close();
    }
  });

  it("with a resource that settles after shutdown returned: nothing is sent", async () => {
    setFlushTimeoutForTests(300);
    const sink = await OtlpSink.start();
    try {
      const { reader, settle } = await expiredReader(sink);
      await Promise.all([reader.shutdown(), reader.forceFlush()]);
      settle();
      await new Promise((resolve) => setTimeout(resolve, 500));
      expect(sink.requests).toEqual([]);
    } finally {
      await sink.close();
    }
  });
});

describe("shutdown after an earlier flush that is stuck on a resource", () => {
  it("still exports a later resource's records that settle before the deadline", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start();
    try {
      const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
      const spans = structSpanProcessor(options);
      const logRecords = structLogRecordProcessor(options);
      const emit = (resource: ReturnType<typeof resourceFromAttributes>, name: string) => {
        new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("t").startSpan(`span ${name}`).end();
        new LoggerProvider({ resource, processors: [logRecords] }).getLogger("t").emit({ body: `record ${name}` });
      };
      const a = pendingResource("svc-a"); // never settles
      const b = pendingResource("svc-b");
      emit(a.resource, "a");
      const flushes = Promise.all([spans.forceFlush(), logRecords.forceFlush()]);
      // Let the flushes start and take their snapshot of held resources (A only) first.
      await new Promise((resolve) => setTimeout(resolve, 50));
      emit(b.resource, "b");
      await flushes; // expires on A

      setTimeout(b.settle, 800);
      const started = performance.now();
      await Promise.all([spans.shutdown(), logRecords.shutdown()]);
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(1_500);

      const sent = () => ({
        spans: sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name),
        logs: sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body),
      });
      expect(sent()).toEqual({ spans: ["span b"], logs: ["record b"] });
      await new Promise((resolve) => setTimeout(resolve, 1_500));
      expect(sent()).toEqual({ spans: ["span b"], logs: ["record b"] });
      for (const request of sink.requests) expect(request.at * 1000).toBeLessThan(returnedAt);
    } finally {
      await sink.close();
    }
  });
});

describe("concurrent shutdowns of one log processor", () => {
  it("share one drain: every record arrives exactly once before either resolves, and cleanup runs once", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.5" });
    try {
      const processor = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const unregisterFlush = vi.fn();
      (processor as unknown as { life: { unregisterFlush?: () => void } }).life.unregisterFlush = unregisterFlush;
      const first = new LoggerProvider({ processors: [processor] });
      const second = new LoggerProvider({ processors: [processor] });
      for (let i = 0; i < 301; i += 1) {
        (i % 2 === 0 ? first : second).getLogger("checkout").emit({ body: `record ${i}` });
      }

      // Every caller gets the same shutdown: one drain, one deadline, one cleanup.
      expect(processor.shutdown()).toBe(processor.shutdown());
      const resolvedAt: number[] = [];
      const started = performance.now();
      await Promise.all(
        [first, second].map((provider) => provider.shutdown().then(() => resolvedAt.push(performance.now())))
      );
      for (const at of resolvedAt) expect(at - started).toBeLessThan(10_000);

      const bodies = sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body);
      expect(bodies).toHaveLength(301);
      expect(new Set(bodies).size).toBe(301);
      const lastArrival = Math.max(...sink.requests.map((r) => r.at * 1000));
      expect(lastArrival).toBeLessThan(Math.min(...resolvedAt));
      expect(unregisterFlush).toHaveBeenCalledTimes(1);

      const count = sink.requests.length;
      await new Promise((resolve) => setTimeout(resolve, 1_000));
      expect(sink.requests).toHaveLength(count);
    } finally {
      await sink.close();
    }
  }, 20_000);
});

describe("a log processor shut down while flushes run", () => {
  it("sends every record exactly once before shutdown returns", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.5" });
    try {
      const processor = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const loggerProvider = new LoggerProvider({ processors: [processor] });
      const logger = loggerProvider.getLogger("checkout");

      logger.emit({ body: "record 0" });
      const flushA = processor.forceFlush();
      await sink.waitFor("/v1/logs"); // A's export is on the wire, answered in 0.5 s.
      for (let i = 1; i <= 201; i += 1) logger.emit({ body: `record ${i}` });
      const flushB = processor.forceFlush();
      await processor.shutdown();

      const bodies = sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body);
      expect(bodies).toHaveLength(202);
      expect(new Set(bodies).size).toBe(202);
      await Promise.all([flushA, flushB]);
    } finally {
      await sink.close();
    }
  }, 15_000);

  it("with ingest never answering: returns within its budget, and no request starts after", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start({ then: "hang" });
    try {
      const processor = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const logger = new LoggerProvider({ processors: [processor] }).getLogger("checkout");
      for (let i = 0; i < 201; i += 1) logger.emit({ body: `record ${i}` });
      void processor.forceFlush();

      const started = performance.now();
      await processor.shutdown();
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(1_500);

      // A retry would come 3 s (the attempt cap) plus about 1 s of backoff after the first.
      await new Promise((resolve) => setTimeout(resolve, 4_500));
      for (const request of sink.to("/v1/logs")) expect(request.at * 1000).toBeLessThan(returnedAt);
    } finally {
      await sink.close();
    }
  }, 15_000);
});
