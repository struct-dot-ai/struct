/**
 * Struct's factories inside an app's `NodeSDK` on OpenTelemetry JS 2 (`@opentelemetry/sdk-node`
 * 0.220), next to the app's own exporters: an in-memory one, and an OTLP exporter that the app's
 * `OTEL_EXPORTER_OTLP_*` point at another vendor. The app's setup owns startup and shutdown.
 */
import { metrics, trace } from "@opentelemetry/api";
import { logs, SeverityNumber } from "@opentelemetry/api-logs";
import { OTLPTraceExporter } from "@opentelemetry/exporter-trace-otlp-proto";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { InMemoryLogRecordExporter, SimpleLogRecordProcessor } from "@opentelemetry/sdk-logs";
import { AggregationTemporality, InMemoryMetricExporter, PeriodicExportingMetricReader } from "@opentelemetry/sdk-metrics";
import { NodeSDK } from "@opentelemetry/sdk-node";
import { BatchSpanProcessor, InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { structLogRecordProcessor, structMetricReader, structSpanProcessor } from "../../src/index.js";
import { countOrdersTwice, expectSameSpans, hostOrderValues, structOrderValues, structSpans } from "../helpers/otel-host.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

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

describe("Struct's factories in a NodeSDK host on OpenTelemetry JS 2", () => {
  it("export the app's spans, logs and metrics to Struct while the app's own exporters get them unchanged", async () => {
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
        new SimpleSpanProcessor(hostSpans),
        new BatchSpanProcessor(new OTLPTraceExporter()),
        structSpanProcessor(options),
      ],
      logRecordProcessors: [new SimpleLogRecordProcessor({ exporter: hostLogs }), structLogRecordProcessor(options)],
      metricReaders: [
        new PeriodicExportingMetricReader({ exporter: hostMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader(options),
      ],
    });
    sdk.start();

    const tracer = trace.getTracer("checkout");
    tracer.startActiveSpan("GET /orders", { attributes: { "http.request.method": "GET" } }, (root) => {
      tracer.startSpan("SELECT orders", { attributes: { "db.system.name": "postgresql" } }).end();
      logs.getLogger("checkout").emit({ severityNumber: SeverityNumber.ERROR, body: "card declined" });
      root.end();
    });
    await countOrdersTwice(metrics.getMeterProvider());
    // The in-memory exporters forget what they hold when they shut down.
    const hostFinishedSpans = hostSpans.getFinishedSpans();
    const hostLogBodies = hostLogs.getFinishedLogRecords().map((r) => r.body);
    const hostOrders = hostOrderValues(hostMetrics);
    await sdk.shutdown();

    const appAttributes = {
      "GET /orders": { "http.request.method": "GET" },
      "SELECT orders": { "db.system.name": "postgresql" },
    };
    expectSameSpans(hostFinishedSpans, structSpans(struct), appAttributes);
    expect(decodeTraces(struct.to("/v1/traces")[0]!.body)[0]!.resource["service.name"]).toBe("checkout-api");

    // The vendor's exporter kept its endpoint and credentials; none reached Struct.
    const [vendorRequest] = vendor.to("/v1/traces");
    expect(vendorRequest!.headers["authorization"]).toBe("Bearer vendor-secret");
    expect(itemsOf(decodeTraces(vendorRequest!.body)).map((s) => s.name).sort()).toEqual(["GET /orders", "SELECT orders"]);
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
});
