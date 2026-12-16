/**
 * Struct's factories, built on OpenTelemetry JS 2, inside an app's `NodeSDK` on OpenTelemetry
 * JS 3 (`@opentelemetry/sdk-node` 0.301, `@opentelemetry/api` 1.10), next to the app's own
 * exporters. JS 3 lives in `test/fixtures/otel-v3` (installed by `install:compat`) and needs
 * Node.js 22.15 or later, its packages' `engines`.
 */
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../../src/index.js";
import {
  countOrdersTwice,
  expectSameSpans,
  fixtureRequire,
  fixtureVersion,
  hostOrderValues,
  nodeAtLeast,
  structOrderValues,
  structSpans,
} from "../helpers/otel-host.js";
import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

const SEVERITY_ERROR = 17;

let struct: OtlpSink;
let vendor: OtlpSink;

beforeAll(async () => {
  struct = await OtlpSink.start();
  vendor = await OtlpSink.start();
});

afterAll(async () => {
  vi.unstubAllEnvs();
  await struct.close();
  await vendor.close();
});

describe.skipIf(!nodeAtLeast(22, 15))("Struct's factories in a NodeSDK host on OpenTelemetry JS 3", () => {
  it("export the app's spans, logs and metrics to Struct while the app's own exporters get them unchanged", async () => {
    const v3 = fixtureRequire("otel-v3");
    const api = v3("@opentelemetry/api");
    const { NodeSDK } = v3("@opentelemetry/sdk-node");
    const { InMemorySpanExporter, SimpleSpanProcessor, BatchSpanProcessor } = v3("@opentelemetry/sdk-trace");
    const { InMemoryLogRecordExporter, SimpleLogRecordProcessor } = v3("@opentelemetry/sdk-logs");
    const { InMemoryMetricExporter, PeriodicExportingMetricReader, AggregationTemporality } = v3("@opentelemetry/sdk-metrics");
    const { OTLPTraceExporter } = v3("@opentelemetry/exporter-trace-otlp-proto");
    const { resourceFromAttributes } = v3("@opentelemetry/resources");
    expect(fixtureVersion("otel-v3", "@opentelemetry/sdk-metrics")).toMatch(/^3\./);
    expect(fixtureVersion("otel-v3", "@opentelemetry/sdk-trace")).toMatch(/^3\./);
    expect(fixtureVersion("otel-v3", "@opentelemetry/sdk-logs")).toMatch(/^3\./);
    expect(fixtureVersion("otel-v3", "@opentelemetry/api")).toBe("1.10.0");

    vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", vendor.endpoint);
    vi.stubEnv("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer vendor-secret");
    const options = { ingestKey: "pk-test", endpoint: struct.endpoint };
    const hostSpans = new InMemorySpanExporter();
    const hostLogs = new InMemoryLogRecordExporter();
    const hostMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const sdk = new NodeSDK({
      resource: resourceFromAttributes({ "service.name": "checkout-api" }),
      autoDetectResources: false,
      instrumentations: [],
      spanProcessors: [
        new SimpleSpanProcessor({ exporter: hostSpans }),
        new BatchSpanProcessor({ exporter: new OTLPTraceExporter() }),
        structSpanProcessor(options),
      ],
      logRecordProcessors: [new SimpleLogRecordProcessor({ exporter: hostLogs }), structLogRecordProcessor(options)],
      metricReaders: [
        new PeriodicExportingMetricReader({ exporter: hostMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader(options),
      ],
    });
    sdk.start();

    const tracer = api.trace.getTracer("checkout");
    tracer.startActiveSpan("GET /orders", { attributes: { "http.request.method": "GET" } }, (root: { end(): void }) => {
      tracer.startSpan("SELECT orders", { attributes: { "db.system.name": "postgresql" } }).end();
      api.logs.getLogger("checkout").emit({ severityNumber: SEVERITY_ERROR, body: "card declined" });
      root.end();
    });
    await countOrdersTwice(api.metrics.getMeterProvider());
    // The in-memory exporters forget what they hold when they shut down.
    const hostFinishedSpans = hostSpans.getFinishedSpans();
    const hostLogBodies = hostLogs.getFinishedLogRecords().map((r: { body: unknown }) => r.body);
    const hostOrders = hostOrderValues(hostMetrics);
    await sdk.shutdown();

    expectSameSpans(hostFinishedSpans, structSpans(struct), {
      "GET /orders": { "http.request.method": "GET" },
      "SELECT orders": { "db.system.name": "postgresql" },
    });
    expect(decodeTraces(struct.to("/v1/traces")[0]!.body)[0]!.resource["service.name"]).toBe("checkout-api");

    const [vendorRequest] = vendor.to("/v1/traces");
    expect(vendorRequest!.headers["authorization"]).toBe("Bearer vendor-secret");
    for (const request of struct.requests) {
      expect(request.headers["authorization"]).toBeUndefined();
      expect(request.headers["x-struct-ingest-key"]).toBe("pk-test");
    }

    expect(hostLogBodies).toEqual(["card declined"]);
    expect(struct.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((r) => r.body)).toEqual(["card declined"]);

    // Struct's reader sends delta, 3 then 2; the app's own reader keeps cumulative, 3 then 5.
    expect(structOrderValues(struct)).toEqual([3, 2]);
    expect(hostOrders).toEqual([3, 5]);
  });

  it("applies structMetricReader() allowlist and drops traceState on OpenTelemetry JS 3", async () => {
    const sink = await OtlpSink.start();
    const v3 = fixtureRequire("otel-v3");
    const api = v3("@opentelemetry/api");
    const { TracerProvider } = v3("@opentelemetry/sdk-trace");
    const {
      AggregationTemporality,
      InMemoryMetricExporter,
      MeterProvider,
      PeriodicExportingMetricReader,
    } = v3("@opentelemetry/sdk-metrics");
    const { resourceFromAttributes } = v3("@opentelemetry/resources");

    const resource = resourceFromAttributes({ "service.name": "v3-app" });
    const hostMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const tracerProvider = new TracerProvider({
      resource,
      spanProcessors: [structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint })],
    });
    const meterProvider = new MeterProvider({
      resource,
      readers: [
        new PeriodicExportingMetricReader({ exporter: hostMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader({
          ingestKey: "pk-test",
          endpoint: sink.endpoint,
          allow: { meters: ["billing"], instruments: ["orders.*"] },
        }),
      ],
    });
    try {
      const parentCtx = api.trace.setSpanContext(api.ROOT_CONTEXT, {
        traceId: "11111111111111111111111111111111",
        spanId: "2222222222222222",
        traceFlags: 1,
        isRemote: true,
        traceState: api.createTraceState().set("sentry.url", "https://example.test/?secret=V3_LEAK"),
      });
      tracerProvider.getTracer("checkout").startSpan("v3.work", {}, parentCtx).end();

      meterProvider.getMeter("billing").createCounter("orders.created").add(4);
      meterProvider.getMeter("billing").createCounter("refunds.created").add(1);
      meterProvider.getMeter("noise").createCounter("orders.created").add(9);
      await Promise.all([tracerProvider.forceFlush(), meterProvider.forceFlush()]);

      for (const req of sink.to("/v1/traces")) {
        expect(req.body.toString("utf8")).not.toContain("V3_LEAK");
      }
      const exportedSpans = structSpans(sink);
      expect(exportedSpans).toHaveLength(1);
      expect(exportedSpans[0]!.traceState).toBe("");

      const exportedMetrics = sink
        .to("/v1/metrics")
        .flatMap((r) => itemsOf(decodeMetrics(r.body)))
        .map((m) => m.name);
      expect(exportedMetrics).toEqual(["orders.created"]);
    } finally {
      await Promise.all([tracerProvider.shutdown(), meterProvider.shutdown()]);
      await sink.close();
    }
  });
});
