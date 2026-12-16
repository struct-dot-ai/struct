/**
 * Flushes with many batches, and with batches ingest refuses. OpenTelemetry's batch
 * span processor sends queued batches at once and fails its flush when any batch fails; its log
 * processor sends batches one at a time. Struct's exporter admits a bounded number of exports and queues the rest
 * (OpenTelemetry's export delegate fails every export past its limit of 30, without retry), and a
 * failed batch never ends the drain: the flush still waits for the other exports, and held
 * records still export as their resource settles.
 */
import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  buildSpanExporter,
  EXPORT_CONNECTIONS,
  holdAgentSetupForTests,
  MAX_CONCURRENT_EXPORTS,
} from "../../src/exporters.js";
import { structLogRecordProcessor, structSpanProcessor } from "../../src/index.js";
import { setFlushTimeoutForTests } from "../../src/otel-factories.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink, type SinkRequest } from "../helpers/otlp-sink.js";

const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);

beforeEach(() => {
  unhandled.length = 0;
  process.on("unhandledRejection", onUnhandled);
});

afterEach(() => {
  process.off("unhandledRejection", onUnhandled);
  setFlushTimeoutForTests();
});

const spanNames = (sink: OtlpSink) =>
  sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name);
const logBodies = (sink: OtlpSink) =>
  sink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((l) => String(l.body));
const spanNamesIn = (request: SinkRequest) => itemsOf(decodeTraces(request.body)).map((s) => s.name);
const logBodiesIn = (request: SinkRequest) => itemsOf(decodeLogs(request.body)).map((l) => String(l.body));

/** The most requests the sink held open at once. */
function peakConcurrency(requests: SinkRequest[]): number {
  const events = requests.flatMap((r) => [
    { t: r.at, d: 1 },
    { t: r.answeredAt ?? Number.POSITIVE_INFINITY, d: -1 },
  ]);
  events.sort((a, b) => a.t - b.t || a.d - b.d);
  let open = 0;
  let peak = 0;
  for (const e of events) {
    open += e.d;
    peak = Math.max(peak, open);
  }
  return peak;
}

describe("a flush of a full queue against a slow, healthy ingest", () => {
  it("of 4,000 spans: every span arrives exactly once, with bounded concurrent exports", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.5" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 4_000; i += 1) tracer.startSpan(`span ${i}`).end();

      const started = performance.now();
      await processor.forceFlush();
      await processor.shutdown();
      // 40 batches, at most 10 at a time, 0.5 s each: about 2 s.
      expect(performance.now() - started).toBeLessThan(10_000);
      const names = spanNames(sink);
      expect(names).toHaveLength(4_000);
      expect(new Set(names).size).toBe(4_000);
      expect(sink.to("/v1/traces")).toHaveLength(40);
      expect(peakConcurrency(sink.requests)).toBeLessThanOrEqual(MAX_CONCURRENT_EXPORTS);
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  }, 20_000);

  it("of 4,000 log records: every record arrives exactly once, with bounded concurrent exports", async () => {
    // OpenTelemetry's batch log processor sends a flush's batches one at a time: 40 × 0.1 s.
    const sink = await OtlpSink.start({ then: "ok:0.1" });
    try {
      const processor = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const logger = new LoggerProvider({ processors: [processor] }).getLogger("t");
      for (let i = 0; i < 4_000; i += 1) logger.emit({ body: `record ${i}` });

      await processor.forceFlush();
      await processor.shutdown();
      const bodies = logBodies(sink);
      expect(bodies).toHaveLength(4_000);
      expect(new Set(bodies).size).toBe(4_000);
      expect(peakConcurrency(sink.requests)).toBeLessThanOrEqual(MAX_CONCURRENT_EXPORTS);
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  }, 20_000);
});

describe("a batch ingest refuses", () => {
  it("during a flush: the flush still waits for the other batches' answers", async () => {
    // The 100th span starts an export at once (answered after 0.5 s); the flush sends the other
    // 101 as two batches, one refused at once with a 400 and one answered after 0.5 s.
    const sink = await OtlpSink.start({ actions: ["ok:0.5", "400", "ok:0.5"], then: "ok" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 201; i += 1) tracer.startSpan(`span ${i}`).end();

      const started = performance.now();
      await processor.forceFlush();
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(5_000);
      const requests = sink.to("/v1/traces");
      expect(requests).toHaveLength(3); // a 400 is not retried
      for (const request of requests) {
        expect(request.answeredAt).toBeDefined();
        expect(request.answeredAt! * 1000).toBeLessThanOrEqual(returnedAt);
      }
      // The refused batch is lost; the other 101 arrive once.
      const names = spanNames(sink);
      expect(names.length).toBe(new Set(names).size);
      expect(names.length).toBeGreaterThanOrEqual(101);
      await processor.shutdown();
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  });

  it("during shutdown: a record whose resource settles 100 ms in still arrives once, for spans and logs", async () => {
    setFlushTimeoutForTests(2_000);
    const spanSink = await OtlpSink.start({ actions: ["400"], then: "ok" });
    const logSink = await OtlpSink.start({ actions: ["400"], then: "ok" });
    try {
      const spans = structSpanProcessor({ ingestKey: "pk-test", endpoint: spanSink.endpoint });
      const logRecords = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: logSink.endpoint });
      let settle!: (value: string) => void;
      const pending = resourceFromAttributes({
        "service.name": "checkout-api",
        "cloud.region": new Promise<string>((resolve) => {
          settle = resolve;
        }),
      });
      const settled = resourceFromAttributes({ "service.name": "checkout-api" });
      for (const [resource, name] of [
        [settled, "refused"],
        [pending, "held"],
      ] as const) {
        new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("t").startSpan(`span ${name}`).end();
        new LoggerProvider({ resource, processors: [logRecords] }).getLogger("t").emit({ body: `record ${name}` });
      }

      setTimeout(() => settle("eu-west-1"), 100);
      const started = performance.now();
      await Promise.all([spans.shutdown(), logRecords.shutdown()]);
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(1_500);

      // The refused record was sent once and lost; the held one arrives once, before shutdown returned.
      expect(spanNames(spanSink)).toEqual(["span refused", "span held"]);
      expect(logBodies(logSink)).toEqual(["record refused", "record held"]);
      await new Promise((resolve) => setTimeout(resolve, 500));
      for (const request of [...spanSink.requests, ...logSink.requests]) {
        expect(request.at * 1000).toBeLessThan(returnedAt);
      }
      expect(spanSink.requests).toHaveLength(2);
      expect(logSink.requests).toHaveLength(2);
      expect(unhandled).toEqual([]);
    } finally {
      await spanSink.close();
      await logSink.close();
    }
  });
});

describe("a flush with exports pending", () => {
  it("waits only for the exports pending when it was called", async () => {
    setFlushTimeoutForTests(3_000);
    // The first batch is answered after 0.5 s; the second answers 200 and then never ends.
    const sink = await OtlpSink.start({ actions: ["ok:0.5", "trickle"], then: "ok" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`first ${i}`).end(); // exports at once

      const started = performance.now();
      const flushing = processor.forceFlush();
      await new Promise((resolve) => setTimeout(resolve, 50));
      // Recorded after the flush began: the batch processor sends them when the first batch ends.
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`second ${i}`).end();
      await flushing;
      const flushedAt = performance.now();
      expect(flushedAt - started).toBeGreaterThan(400);
      expect(flushedAt - started).toBeLessThan(1_200);
      const [first, second] = await sink.waitFor("/v1/traces", 2);
      expect(first!.answeredAt).toBeDefined();
      expect(second!.answeredAt).toBeUndefined(); // still open

      // A later flush, which does wait for that export, still ends within its budget.
      setFlushTimeoutForTests(1_000);
      const later = performance.now();
      await processor.forceFlush();
      expect(performance.now() - later).toBeLessThan(1_500);
      await processor.shutdown();
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  });

  it("of 150 spans: waits for the running batch and its own, not for spans recorded after it began", async () => {
    setFlushTimeoutForTests(3_000);
    // The automatic batch of 100 answers after 0.5 s, the flushed 50 after 0.7 s, and the batch
    // of later spans, which the batch processor sends at 0.5 s, never ends.
    const sink = await OtlpSink.start({ actions: ["ok:0.5", "ok:0.7", "trickle"], then: "ok" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 150; i += 1) tracer.startSpan(`first ${i}`).end();

      const started = performance.now();
      const flushing = processor.forceFlush();
      await new Promise((resolve) => setTimeout(resolve, 50));
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`later ${i}`).end();
      await flushing;
      const took = performance.now() - started;
      expect(took).toBeGreaterThan(600);
      expect(took).toBeLessThan(1_200);
      const requests = await sink.waitFor("/v1/traces", 3);
      expect(requests[0]!.answeredAt).toBeDefined();
      expect(requests[1]!.answeredAt).toBeDefined();
      expect(requests[2]!.answeredAt).toBeUndefined(); // still open
      expect(spanNames(sink).filter((n) => n.startsWith("first "))).toHaveLength(150);

      setFlushTimeoutForTests(1_000);
      const later = performance.now();
      await processor.forceFlush();
      expect(performance.now() - later).toBeLessThan(1_500);
      await processor.shutdown();
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  });

  it("of 100 log records: waits for the running batch, not for the later batch the log processor sends as its flush ends", async () => {
    setFlushTimeoutForTests(3_000);
    const sink = await OtlpSink.start({ actions: ["ok:0.5", "trickle"], then: "ok" });
    try {
      const processor = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const logger = new LoggerProvider({ processors: [processor] }).getLogger("t");
      for (let i = 0; i < 100; i += 1) logger.emit({ body: `first ${i}` }); // exports at once

      const started = performance.now();
      const flushing = processor.forceFlush();
      await new Promise((resolve) => setTimeout(resolve, 50));
      for (let i = 0; i < 100; i += 1) logger.emit({ body: `later ${i}` });
      await flushing;
      const took = performance.now() - started;
      expect(took).toBeGreaterThan(400);
      expect(took).toBeLessThan(1_200);
      const requests = await sink.waitFor("/v1/logs", 2);
      expect(requests[0]!.answeredAt).toBeDefined();
      expect(requests[1]!.answeredAt).toBeUndefined(); // still open

      setFlushTimeoutForTests(1_000);
      const later = performance.now();
      await processor.forceFlush();
      expect(performance.now() - later).toBeLessThan(1_500);
      await processor.shutdown();
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  });
});

describe("a flush after an earlier flush expired on a resource that never settles", () => {
  it("still drains: other resources' records arrive and are answered before each flush returns", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start({ then: "ok:0.1" });
    try {
      const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
      const spans = structSpanProcessor(options);
      const logRecords = structLogRecordProcessor(options);
      const record = (resource: ReturnType<typeof resourceFromAttributes>, name: string) => {
        new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("t").startSpan(`span ${name}`).end();
        new LoggerProvider({ resource, processors: [logRecords] }).getLogger("t").emit({ body: `record ${name}` });
      };
      const flushBoth = async () => {
        await Promise.all([spans.forceFlush(), logRecords.forceFlush()]);
        return performance.now();
      };
      const pendingResource = (service: string, settle?: (resolve: (v: string) => void) => void) =>
        resourceFromAttributes({
          "service.name": service,
          "cloud.region": new Promise<string>((resolve) => settle?.(resolve)),
        });
      const answeredBy = (name: string, at: number) => {
        const sent = sink.requests.filter(
          (r) =>
            (r.path.startsWith("/v1/traces") && spanNamesIn(r).includes(`span ${name}`)) ||
            (r.path.startsWith("/v1/logs") && logBodiesIn(r).includes(`record ${name}`))
        );
        expect(sent, name).toHaveLength(2);
        for (const r of sent) expect(r.answeredAt! * 1000, name).toBeLessThanOrEqual(at);
      };

      record(pendingResource("svc-a"), "a"); // never settles
      await flushBoth(); // expires on A
      expect(sink.requests).toEqual([]);

      record(resourceFromAttributes({ "service.name": "svc-b" }), "b"); // ready
      answeredBy("b", await flushBoth());

      record(pendingResource("svc-c", (resolve) => setTimeout(() => resolve("eu-west-1"), 200)), "c");
      answeredBy("c", await flushBoth());

      // Repeated flushes leave nothing attached to A, which stays held.
      for (let i = 0; i < 3; i += 1) await flushBoth();
      for (const processor of [spans, logRecords]) {
        const gate = (processor as unknown as { pending: { held: number; watchers: number } }).pending;
        expect(gate.held).toBe(1);
        expect(gate.watchers).toBe(0);
      }
      expect(sink.to("/v1/traces").some((r) => spanNamesIn(r).includes("span a"))).toBe(false);
      await Promise.all([spans.shutdown(), logRecords.shutdown()]);
      expect(unhandled).toEqual([]);
    } finally {
      await sink.close();
    }
  }, 20_000);
});

describe("an exporter's first exports", () => {
  it("share one connection agent while the transport sets up", async () => {
    const sink = await OtlpSink.start();
    let release!: () => void;
    holdAgentSetupForTests(
      new Promise<void>((resolve) => {
        release = resolve;
      })
    );
    try {
      const captured = new InMemorySpanExporter();
      const tracer = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(captured)] }).getTracer("t");
      for (let i = 0; i < 10; i += 1) tracer.startSpan(`span ${i}`).end();
      const exporter = buildSpanExporter({ endpoint: sink.endpoint, ingestKey: "pk-test" }, { debug: () => undefined });
      // Ten exports at once, all waiting for the transport's first setup.
      const results = captured.getFinishedSpans().map(
        (span) => new Promise<number>((resolve) => exporter.export([span], (result) => resolve(result.code)))
      );
      await new Promise((resolve) => setTimeout(resolve, 50));
      release();
      expect(await Promise.all(results)).toEqual(Array(10).fill(0));
      const connections = (exporter as unknown as { [EXPORT_CONNECTIONS]: { agents: number; close(): void } })[
        EXPORT_CONNECTIONS
      ];
      expect(connections.agents).toBe(1);
      expect(sink.to("/v1/traces")).toHaveLength(10);
      connections.close();
    } finally {
      holdAgentSetupForTests();
      await sink.close();
    }
  });
});
