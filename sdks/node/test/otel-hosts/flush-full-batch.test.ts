/**
 * A span flush waits for a full batch already being exported. OpenTelemetry's batch
 * span processor exports a batch of 100 at once, off its queue, and its own flush drains only
 * what is still queued; Struct's flush also waits on its exporter's in-flight exports.
 */
import { resourceFromAttributes } from "@opentelemetry/resources";
import { BasicTracerProvider } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it } from "vitest";

import { structSpanProcessor } from "../../src/index.js";
import { setFlushTimeoutForTests } from "../../src/otel-factories.js";
import { decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

afterEach(() => {
  setFlushTimeoutForTests();
});

const spanNames = (sink: OtlpSink) => sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name);

describe("a span flush with a full batch already exporting", () => {
  it("of 100 settled spans: waits for ingest's answer, with all 100 delivered", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.5" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`span ${i}`).end(); // the 100th starts an export

      const started = performance.now();
      await processor.forceFlush();
      expect(performance.now() - started).toBeGreaterThan(400);
      const names = spanNames(sink);
      expect(names).toHaveLength(100);
      expect(new Set(names).size).toBe(100);
      await processor.shutdown();
    } finally {
      await sink.close();
    }
  });

  it("of 100 held spans whose resource settles during the flush: waits for ingest's answer", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.5" });
    try {
      let settle!: (value: string) => void;
      const resource = resourceFromAttributes({
        "service.name": "checkout-api",
        "cloud.region": new Promise<string>((resolve) => {
          settle = resolve;
        }),
      });
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ resource, spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`span ${i}`).end();

      setTimeout(() => settle("eu-west-1"), 100);
      const started = performance.now();
      await processor.forceFlush();
      expect(performance.now() - started).toBeGreaterThan(500);
      const names = spanNames(sink);
      expect(names).toHaveLength(100);
      expect(new Set(names).size).toBe(100);
      await processor.shutdown();
    } finally {
      await sink.close();
    }
  });

  it("with ingest never answering: still returns within the budget", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start({ then: "hang" });
    try {
      const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("t");
      for (let i = 0; i < 100; i += 1) tracer.startSpan(`span ${i}`).end();

      const started = performance.now();
      await processor.forceFlush();
      expect(performance.now() - started).toBeLessThan(1_500);
      await processor.shutdown();
    } finally {
      await sink.close();
    }
  });
});
