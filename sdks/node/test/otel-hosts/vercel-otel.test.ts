/**
 * Struct's factories inside `registerOTel()` from `@vercel/otel` 2, the standard OpenTelemetry
 * setup on Next.js. `@vercel/otel` bundles its own copy of OpenTelemetry's SDK, so its providers
 * are never the copy Struct's processors and reader were built with.
 */
import { metrics, trace } from "@opentelemetry/api";
import { logs, SeverityNumber } from "@opentelemetry/api-logs";
import { InMemoryLogRecordExporter, SimpleLogRecordProcessor } from "@opentelemetry/sdk-logs";
import { AggregationTemporality, InMemoryMetricExporter, PeriodicExportingMetricReader } from "@opentelemetry/sdk-metrics";
import { InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { registerOTel } from "@vercel/otel";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../../src/index.js";
import { countOrdersTwice, expectSameSpans, hostOrderValues, structOrderValues, structSpans } from "../helpers/otel-host.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

let struct: OtlpSink;

beforeAll(async () => {
  struct = await OtlpSink.start();
});

afterAll(async () => {
  await struct.close();
});

interface Flushable {
  forceFlush(): Promise<void>;
}

describe("Struct's factories in a @vercel/otel host", () => {
  it("export the app's spans, logs and metrics to Struct while the app's own processors get them unchanged", async () => {
    const options = { ingestKey: "pk-test", endpoint: struct.endpoint };
    const hostSpans = new InMemorySpanExporter();
    const hostLogs = new InMemoryLogRecordExporter();
    const hostMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const spans = structSpanProcessor(options);
    const logRecords = structLogRecordProcessor(options);
    const reader = structMetricReader(options);
    registerOTel({
      serviceName: "checkout-web",
      instrumentations: [],
      spanProcessors: [new SimpleSpanProcessor(hostSpans), spans],
      logRecordProcessors: [new SimpleLogRecordProcessor({ exporter: hostLogs }), logRecords],
      metricReaders: [new PeriodicExportingMetricReader({ exporter: hostMetrics, exportIntervalMillis: 60_000 }), reader],
    });

    const tracer = trace.getTracer("checkout");
    tracer.startActiveSpan("GET /orders", { attributes: { "http.request.method": "GET" } }, (root) => {
      tracer.startSpan("SELECT orders", { attributes: { "db.system.name": "postgresql" } }).end();
      logs.getLogger("checkout").emit({ severityNumber: SeverityNumber.ERROR, body: "card declined" });
      root.end();
    });
    // @vercel/otel flushes span processors itself at the end of a request; here the test does,
    // through the providers it registered.
    const tracerProvider = (trace.getTracerProvider() as unknown as { getDelegate(): Flushable }).getDelegate();
    await tracerProvider.forceFlush();
    await (logs.getLoggerProvider() as unknown as Flushable).forceFlush();
    await countOrdersTwice(metrics.getMeterProvider());
    await struct.waitFor("/v1/traces");

    expectSameSpans(hostSpans.getFinishedSpans(), structSpans(struct), {
      "GET /orders": { "http.request.method": "GET" },
      "SELECT orders": { "db.system.name": "postgresql" },
    });
    expect(decodeTraces(struct.to("/v1/traces")[0]!.body)[0]!.resource["service.name"]).toBe("checkout-web");

    expect(hostLogs.getFinishedLogRecords().map((r) => r.body)).toEqual(["card declined"]);
    await struct.waitFor("/v1/logs");
    expect(struct.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body)).toEqual(["card declined"]);

    // Struct's reader sends delta, 3 then 2; the app's own reader keeps cumulative, 3 then 5.
    expect(structOrderValues(struct)).toEqual([3, 2]);
    expect(hostOrderValues(hostMetrics)).toEqual([3, 5]);
    for (const request of struct.requests) expect(request.headers["x-struct-ingest-key"]).toBe("pk-test");
  });
});
