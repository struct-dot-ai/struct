/**
 * `structSpanProcessor()`, `structLogRecordProcessor()` and `structMetricReader()` inside an app's
 * own providers. The host here is OpenTelemetry JS 2's plain providers,
 * never registered; `test/otel-hosts/` plugs the factories into real host setups.
 */
import { createTraceState, ROOT_CONTEXT, trace, TraceFlags } from "@opentelemetry/api";
import { SeverityNumber } from "@opentelemetry/api-logs";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from "@opentelemetry/sdk-logs";
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  InstrumentType,
  MeterProvider,
  PeriodicExportingMetricReader,
} from "@opentelemetry/sdk-metrics";
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { ContentCaptureMode } from "../src/content-capture.js";
import { StructSDK } from "../src/core.js";
import { buildLogExporter, buildMetricExporter, buildSpanExporter } from "../src/exporters.js";
import {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "../src/otel-factories.js";
import * as publicApi from "../src/index.js";
import {
  decodeLogs,
  decodeMetrics,
  decodeTraces,
  itemsOf,
  OTLP_CUMULATIVE,
  OTLP_DELTA,
  OtlpSink,
} from "./helpers/otlp-sink.js";

const HOST_RESOURCE = resourceFromAttributes({ "service.name": "host-app", "deployment.environment.name": "test" });

/** The app's providers, built the way an app builds them, never registered. */
function hostProviders(options: Parameters<typeof structSpanProcessor>[0]) {
  const tracerProvider = new BasicTracerProvider({
    resource: HOST_RESOURCE,
    spanProcessors: [structSpanProcessor(options)],
  });
  const loggerProvider = new LoggerProvider({
    resource: HOST_RESOURCE,
    processors: [structLogRecordProcessor(options)],
  });
  const reader = structMetricReader(options);
  const meterProvider = new MeterProvider({ resource: HOST_RESOURCE, readers: [reader] });
  return {
    tracerProvider,
    loggerProvider,
    meterProvider,
    reader,
    async flush() {
      await Promise.all([tracerProvider.forceFlush(), loggerProvider.forceFlush(), meterProvider.forceFlush()]);
    },
    async shutdown() {
      await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]);
    },
  };
}

/** One span, one log record and a counter, histogram and up-down counter, all from the app. */
function emitAll(host: ReturnType<typeof hostProviders>): void {
  const span = host.tracerProvider.getTracer("checkout").startSpan("charge card", {
    attributes: { "order.id": "o-1" },
  });
  span.end();
  host.loggerProvider.getLogger("checkout").emit({
    severityNumber: SeverityNumber.WARN,
    severityText: "WARN",
    body: "card declined",
    attributes: { "order.id": "o-1" },
  });
  const meter = host.meterProvider.getMeter("checkout");
  meter.createCounter("orders").add(5);
  meter.createHistogram("order.amount").record(12);
  meter.createUpDownCounter("carts.open").add(3);
}

let sink: OtlpSink;

beforeEach(async () => {
  sink = await OtlpSink.start();
  // The factories' own environment variables must not leak in from the machine running the tests.
  vi.stubEnv("STRUCT_INGEST_KEY", undefined);
  vi.stubEnv("STRUCT_INGEST_URL", undefined);
});

afterEach(async () => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
  await sink.close();
});

describe("Struct's factories in the app's own providers", () => {
  it("are exported from the package", () => {
    expect(publicApi.structSpanProcessor).toBe(structSpanProcessor);
    expect(publicApi.structLogRecordProcessor).toBe(structLogRecordProcessor);
    expect(publicApi.structMetricReader).toBe(structMetricReader);
  });

  it("export spans, log records and metrics to /v1/traces, /v1/logs and /v1/metrics with the ingest key", async () => {
    const ingestKey = "sk-v1.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.hha7aRkVrxhpz4hF0Vl4x4GlEeixWrGj9eDfZrlEKB8";
    const host = hostProviders({ ingestKey, endpoint: `${sink.endpoint}/` });
    emitAll(host);
    await host.flush();

    for (const path of ["/v1/traces", "/v1/logs", "/v1/metrics"]) {
      const [request] = await sink.waitFor(path);
      expect(request!.headers["x-struct-ingest-key"]).toBe(ingestKey);
      expect(request!.headers["authorization"]).toBeUndefined();
      expect(request!.headers["content-type"]).toBe("application/x-protobuf");
      expect(request!.headers["content-encoding"]).toBeUndefined();
      expect(request!.headers["user-agent"]).toMatch(/^OTel-OTLP-Exporter-JavaScript\//);
    }

    const traces = decodeTraces(sink.to("/v1/traces")[0]!.body);
    expect(traces[0]!.resource["service.name"]).toBe("host-app");
    expect(traces[0]!.scope).toBe("checkout");
    expect(itemsOf(traces)).toEqual([
      expect.objectContaining({ name: "charge card", attributes: { "order.id": "o-1" } }),
    ]);

    const logs = decodeLogs(sink.to("/v1/logs")[0]!.body);
    expect(logs[0]!.resource["service.name"]).toBe("host-app");
    expect(itemsOf(logs)).toEqual([{ severityText: "WARN", body: "card declined", attributes: { "order.id": "o-1" } }]);

    const metrics = itemsOf(decodeMetrics(sink.to("/v1/metrics")[0]!.body));
    expect(metrics.map((m) => m.name).sort()).toEqual(["carts.open", "order.amount", "orders"]);
    await host.shutdown();
  });

  it("send counters and histograms as delta, up-down counters as cumulative", async () => {
    const host = hostProviders({ ingestKey: "pk-test", endpoint: sink.endpoint });
    const meter = host.meterProvider.getMeter("checkout");
    const orders = meter.createCounter("orders");
    const amounts = meter.createHistogram("order.amount");
    const open = meter.createUpDownCounter("carts.open");

    orders.add(5);
    amounts.record(12);
    open.add(3);
    await host.meterProvider.forceFlush();
    orders.add(2);
    amounts.record(7);
    open.add(1);
    await host.meterProvider.forceFlush();

    const [first, second] = (await sink.waitFor("/v1/metrics", 2)).map((r) => itemsOf(decodeMetrics(r.body)));
    const byName = (batch: typeof first) => Object.fromEntries(batch!.map((m) => [m.name, m]));
    expect(byName(first)["orders"]).toMatchObject({ kind: "sum", temporality: OTLP_DELTA, values: [5] });
    expect(byName(second)["orders"]).toMatchObject({ kind: "sum", temporality: OTLP_DELTA, values: [2] });
    expect(byName(first)["order.amount"]).toMatchObject({ kind: "histogram", temporality: OTLP_DELTA, values: [1] });
    expect(byName(second)["order.amount"]).toMatchObject({ kind: "histogram", temporality: OTLP_DELTA, values: [1] });
    expect(byName(second)["carts.open"]).toMatchObject({ kind: "sum", temporality: OTLP_CUMULATIVE, values: [4] });

    expect(host.reader.selectAggregationTemporality(InstrumentType.COUNTER)).toBe(AggregationTemporality.DELTA);
    expect(host.reader.selectAggregationTemporality(InstrumentType.OBSERVABLE_COUNTER)).toBe(AggregationTemporality.DELTA);
    expect(host.reader.selectAggregationTemporality(InstrumentType.HISTOGRAM)).toBe(AggregationTemporality.DELTA);
    expect(host.reader.selectAggregationTemporality(InstrumentType.UP_DOWN_COUNTER)).toBe(AggregationTemporality.CUMULATIVE);
    expect(host.reader.selectAggregationTemporality(InstrumentType.GAUGE)).toBe(AggregationTemporality.CUMULATIVE);
    await host.shutdown();
  });

  it("never read OTEL_EXPORTER_OTLP_*: the app's vendor endpoint, headers, timeout, compression, TLS files and temporality stay out", async () => {
    const vendor = await OtlpSink.start();
    try {
      vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", vendor.endpoint);
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", `${vendor.endpoint}/v1/traces`);
      vi.stubEnv("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", `${vendor.endpoint}/v1/logs`);
      vi.stubEnv("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", `${vendor.endpoint}/v1/metrics`);
      vi.stubEnv("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer vendor-secret,x-struct-ingest-key=pk-vendor");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-honeycomb-team=vendor-traces");
      vi.stubEnv("OTEL_EXPORTER_OTLP_LOGS_HEADERS", "x-honeycomb-team=vendor-logs");
      vi.stubEnv("OTEL_EXPORTER_OTLP_METRICS_HEADERS", "x-honeycomb-team=vendor-metrics");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TIMEOUT", "1");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "1");
      vi.stubEnv("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CERTIFICATE", "/nonexistent/vendor-ca.pem");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CLIENT_KEY", "/nonexistent/vendor-client.key");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE", "/nonexistent/vendor-client.pem");
      vi.stubEnv("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", "cumulative");
      const host = hostProviders({ ingestKey: "pk-test", endpoint: sink.endpoint });
      emitAll(host);
      await host.flush();

      for (const path of ["/v1/traces", "/v1/logs", "/v1/metrics"]) {
        const [request] = await sink.waitFor(path);
        expect(request!.headers["x-struct-ingest-key"]).toBe("pk-test");
        expect(request!.headers["authorization"]).toBeUndefined();
        expect(request!.headers["x-honeycomb-team"]).toBeUndefined();
        expect(request!.headers["content-encoding"]).toBeUndefined();
      }
      const metrics = itemsOf(decodeMetrics(sink.to("/v1/metrics")[0]!.body));
      expect(metrics.find((m) => m.name === "orders")).toMatchObject({ temporality: OTLP_DELTA });
      expect(vendor.requests).toEqual([]);
      await host.shutdown();
    } finally {
      await vendor.close();
    }
  });

  it("fall back to STRUCT_INGEST_KEY and STRUCT_INGEST_URL, and options win over them", async () => {
    vi.stubEnv("STRUCT_INGEST_KEY", "pk-from-env");
    vi.stubEnv("STRUCT_INGEST_URL", `${sink.endpoint}//`);
    const fromEnv = structSpanProcessor();
    const fromOptions = structSpanProcessor({ ingestKey: "pk-from-options" });
    const host = new BasicTracerProvider({ spanProcessors: [fromEnv] });
    host.getTracer("t").startSpan("from env").end();
    await host.forceFlush();
    const other = new BasicTracerProvider({ spanProcessors: [fromOptions] });
    other.getTracer("t").startSpan("from options").end();
    await other.forceFlush();

    const keys = (await sink.waitFor("/v1/traces", 2)).map((r) => r.headers["x-struct-ingest-key"]);
    expect(keys.sort()).toEqual(["pk-from-env", "pk-from-options"]);
    await Promise.all([host.shutdown(), other.shutdown()]);
  });

  it("register no global provider, context manager or propagator, and add no process hooks", async () => {
    const apiGlobal = Symbol.for("opentelemetry.js.api.1");
    const logsGlobal = Symbol.for("io.opentelemetry.js.api.logs");
    const before = {
      api: (globalThis as Record<symbol, unknown>)[apiGlobal],
      logs: (globalThis as Record<symbol, unknown>)[logsGlobal],
    };
    const events = ["beforeExit", "exit", "SIGINT", "SIGTERM", "uncaughtException", "unhandledRejection"] as const;
    const listeners = events.map((e) => process.listenerCount(e));

    const host = hostProviders({ ingestKey: "pk-test", endpoint: sink.endpoint });
    emitAll(host);
    await host.flush();
    await sink.waitFor("/v1/metrics");
    await host.shutdown();

    expect((globalThis as Record<symbol, unknown>)[apiGlobal]).toBe(before.api);
    expect((globalThis as Record<symbol, unknown>)[logsGlobal]).toBe(before.logs);
    expect(before.api).toBeUndefined();
    expect(events.map((e) => process.listenerCount(e))).toEqual(listeners);
  });

  it("stop exporting once the app's providers shut them down", async () => {
    const host = hostProviders({ ingestKey: "pk-test", endpoint: sink.endpoint });
    await host.shutdown();
    emitAll(host);
    await host.flush();
    await new Promise((resolve) => setTimeout(resolve, 1_200));
    expect(sink.requests).toEqual([]);
  });

  it("put the 3 s attempt cap beneath each exporter's retries", () => {
    const target = { endpoint: "http://127.0.0.1:9", ingestKey: "pk-test" };
    const logger = { debug: vi.fn() };
    for (const exporter of [
      buildSpanExporter(target, logger),
      buildLogExporter(target, logger),
      buildMetricExporter(target, logger),
    ]) {
      const http = (exporter as unknown as { _delegate: { _transport: { _transport: object } } })._delegate._transport
        ._transport;
      expect(http.constructor.name).toBe("AttemptTimeoutTransport");
    }
    expect(logger.debug).not.toHaveBeenCalled();
  });

  it("run a flush registry's unregister hook once when the app's providers shut them down", async () => {
    // The seam the per-request flush joins through: a factory sets `unregisterFlush` (on the
    // processors' lifecycle, on the reader itself) when it registers a component, and the
    // component's shutdown runs it.
    const options = { ingestKey: "pk-test", endpoint: sink.endpoint };
    const spans = structSpanProcessor(options);
    const logRecords = structLogRecordProcessor(options);
    const reader = structMetricReader(options);
    const owners = [
      (spans as unknown as { life: object }).life,
      (logRecords as unknown as { life: object }).life,
      reader,
    ] as Array<{ unregisterFlush?: () => void }>;
    const hooks = owners.map((component) => {
      const hook = vi.fn();
      component.unregisterFlush = hook;
      return hook;
    });
    const tracerProvider = new BasicTracerProvider({ spanProcessors: [spans] });
    const loggerProvider = new LoggerProvider({ processors: [logRecords] });
    const meterProvider = new MeterProvider({ readers: [reader] });
    await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]);
    await Promise.all([spans.shutdown(), logRecords.shutdown()]);
    for (const hook of hooks) expect(hook).toHaveBeenCalledTimes(1);
  });
});

describe("Struct's factories retry an attempt that gets no answer within 3 s", () => {
  it("each signal's first attempt gives up after 3 s, and the next one delivers it", async () => {
    // Each path's first request hangs and its second gets 200; the three signals run at once.
    const scripted = await OtlpSink.start({ actions: ["hang", "hang", "hang"], then: "ok" });
    try {
      const host = hostProviders({ ingestKey: "pk-test", endpoint: scripted.endpoint });
      emitAll(host);
      const started = performance.now() / 1000;
      await host.flush();
      const took = performance.now() / 1000 - started;

      for (const path of ["/v1/traces", "/v1/logs", "/v1/metrics"]) {
        const [first, second] = scripted.to(path);
        expect(first, path).toBeDefined();
        expect(second, path).toBeDefined();
        const gap = second!.at - first!.at;
        expect(gap, path).toBeGreaterThan(3.5);
        expect(gap, path).toBeLessThan(5.5);
      }
      expect(took).toBeLessThan(10);
      await host.shutdown();
    } finally {
      await scripted.close();
    }
  }, 20_000);
});

describe("Struct's factories never throw into the app", () => {
  it("without an ingest key, return processors and a reader that do nothing, after one warning each", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const host = hostProviders({ endpoint: sink.endpoint });
    emitAll(host);
    await host.flush();
    await host.shutdown();

    expect(sink.requests).toEqual([]);
    const lines = warn.mock.calls.map((c) => String(c[0]));
    expect(lines).toEqual([
      expect.stringContaining("structSpanProcessor() is off: no ingest key"),
      expect.stringContaining("structLogRecordProcessor() is off: no ingest key"),
      expect.stringContaining("structMetricReader() is off: no ingest key"),
    ]);
    expect(lines[0]).toContain("STRUCT_INGEST_KEY");
  });

  it.each([["not a url"], ["ftp://ingest.example.com"], [""]])(
    "with endpoint %j, return processors and a reader that do nothing",
    async (endpoint) => {
      const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
      const host = hostProviders({ ingestKey: "pk-test", endpoint });
      emitAll(host);
      await host.flush();
      await host.shutdown();
      expect(sink.requests).toEqual([]);
      expect(warn).toHaveBeenCalledTimes(3);
      expect(String(warn.mock.calls[0]![0])).toContain("is not an http(s) URL");
    }
  );

  it("take options that aren't an object as no options", () => {
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    for (const options of [null, 42, "pk-test"]) {
      expect(() => structSpanProcessor(options as never)).not.toThrow();
      expect(() => structLogRecordProcessor(options as never)).not.toThrow();
      expect(() => structMetricReader(options as never)).not.toThrow();
    }
  });

  it("take options that aren't an object as no options, so STRUCT_INGEST_KEY and STRUCT_INGEST_URL still apply", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    vi.stubEnv("STRUCT_INGEST_KEY", "pk-from-env");
    vi.stubEnv("STRUCT_INGEST_URL", sink.endpoint);
    const host = new BasicTracerProvider({ spanProcessors: [structSpanProcessor(null as never)] });
    host.getTracer("t").startSpan("from env").end();
    await host.forceFlush();
    const [request] = await sink.waitFor("/v1/traces");
    expect(request!.headers["x-struct-ingest-key"]).toBe("pk-from-env");
    expect(warn).not.toHaveBeenCalled();
    await host.shutdown();
  });

  it("keep a span or log record they can't read out of the host's call", async () => {
    vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const spans = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
    const logs = structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
    expect(() => spans.onStart(null as never, null as never)).not.toThrow();
    expect(() => spans.onEnd({} as never)).not.toThrow();
    expect(() => spans.onEnd(null as never)).not.toThrow();
    expect(() => logs.onEmit(null as never)).not.toThrow();
    await expect(spans.forceFlush()).resolves.toBeUndefined();
    await expect(logs.forceFlush()).resolves.toBeUndefined();
    await expect(spans.shutdown()).resolves.toBeUndefined();
    await expect(logs.shutdown()).resolves.toBeUndefined();
  });
});

describe("Struct's factories honor explicit serviceName, serviceVersion, and environment", () => {
  it("writes explicit identity on Struct's export copy for spans, logs, and metrics without mutating host resources", async () => {
    const hostSpans = new InMemorySpanExporter();
    const hostLogs = new InMemoryLogRecordExporter();
    const hostMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const options = {
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      serviceName: "struct-svc",
      serviceVersion: "3.1.4",
      environment: "production",
    };
    const tracerProvider = new BasicTracerProvider({
      resource: HOST_RESOURCE,
      spanProcessors: [new SimpleSpanProcessor(hostSpans), structSpanProcessor(options)],
    });
    const loggerProvider = new LoggerProvider({
      resource: HOST_RESOURCE,
      processors: [new SimpleLogRecordProcessor({ exporter: hostLogs }), structLogRecordProcessor(options)],
    });
    const meterProvider = new MeterProvider({
      resource: HOST_RESOURCE,
      readers: [
        new PeriodicExportingMetricReader({ exporter: hostMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader(options),
      ],
    });
    try {
      tracerProvider.getTracer("checkout").startSpan("charge").end();
      loggerProvider.getLogger("checkout").emit({ severityNumber: SeverityNumber.INFO, body: "charged" });
      meterProvider.getMeter("checkout").createCounter("orders").add(1);
      await Promise.all([tracerProvider.forceFlush(), loggerProvider.forceFlush(), meterProvider.forceFlush()]);

      for (const batch of [
        ...decodeTraces(sink.to("/v1/traces")[0]!.body),
        ...decodeLogs(sink.to("/v1/logs")[0]!.body),
        ...decodeMetrics(sink.to("/v1/metrics")[0]!.body),
      ]) {
        expect(batch.resource["service.name"]).toBe("struct-svc");
        expect(batch.resource["service.version"]).toBe("3.1.4");
        expect(batch.resource["deployment.environment.name"]).toBe("production");
        expect(batch.resource["deployment.environment"]).toBe("production");
      }

      // Host resource and sibling exporters remain untouched.
      expect(HOST_RESOURCE.attributes["service.name"]).toBe("host-app");
      expect(HOST_RESOURCE.attributes["deployment.environment.name"]).toBe("test");
      expect(HOST_RESOURCE.attributes["deployment.environment"]).toBeUndefined();
      expect(hostSpans.getFinishedSpans()[0]!.resource.attributes["service.name"]).toBe("host-app");
      expect(hostLogs.getFinishedLogRecords()[0]!.resource.attributes["service.name"]).toBe("host-app");
      expect(hostMetrics.getMetrics()[0]!.resource.attributes["service.name"]).toBe("host-app");
    } finally {
      await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]);
    }
  });
});

describe("Struct exports drop W3C traceState without mutating live context", () => {
  const PARENT_URL = "https://api.stripe.com/v1/customers?email=LEAK_PARENT@example.com&key=SECRET";
  const LINK_URL = "https://s3.amazonaws.com/bucket/obj?X-Amz-Signature=LEAK_LINK";
  const PARENT_SERIALIZED = `sentry.url=${PARENT_URL}`;
  const LINK_SERIALIZED = `sentry.url=${LINK_URL}`;

  it("drops traceState from exported spans, parent contexts, links, and log spanContexts while leaving live objects and sibling exporters untouched", async () => {
    const hostSpans = new InMemorySpanExporter();
    const hostLogs = new InMemoryLogRecordExporter();
    const tracerProvider = new BasicTracerProvider({
      resource: HOST_RESOURCE,
      spanProcessors: [
        new SimpleSpanProcessor(hostSpans),
        structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint }),
      ],
    });
    const loggerProvider = new LoggerProvider({
      resource: HOST_RESOURCE,
      processors: [
        new SimpleLogRecordProcessor({ exporter: hostLogs }),
        structLogRecordProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint }),
      ],
    });
    try {
      // Sentry's sampler sets `sentry.url` via `.set()`, which accepts full URLs with query strings.
      const parentSpanContext = {
        traceId: "11111111111111111111111111111111",
        spanId: "2222222222222222",
        traceFlags: TraceFlags.SAMPLED,
        isRemote: true,
        traceState: createTraceState().set("sentry.url", PARENT_URL),
      };
      const linkSpanContext = {
        traceId: "33333333333333333333333333333333",
        spanId: "4444444444444444",
        traceFlags: TraceFlags.SAMPLED,
        isRemote: true,
        traceState: createTraceState().set("sentry.url", LINK_URL),
      };

      const parentCtx = trace.setSpanContext(ROOT_CONTEXT, parentSpanContext);
      const child = tracerProvider
        .getTracer("checkout")
        .startSpan("GET /stripe", { links: [{ context: linkSpanContext }] }, parentCtx);
      const childCtx = trace.setSpan(parentCtx, child);

      // Emit a log record referencing the child span context (which carries the inherited traceState).
      loggerProvider.getLogger("checkout").emit({
        severityNumber: SeverityNumber.INFO,
        body: "outbound request",
        context: childCtx,
      });
      child.end();

      await Promise.all([tracerProvider.forceFlush(), loggerProvider.forceFlush()]);

      // Assert no LEAK or sentry.url reached Struct's OTLP sink on traces or logs.
      const traceRequests = await sink.waitFor("/v1/traces");
      const logRequests = await sink.waitFor("/v1/logs");
      for (const req of [...traceRequests, ...logRequests]) {
        const wireText = req.body.toString("utf8");
        expect(wireText).not.toContain("LEAK");
        expect(wireText).not.toContain("sentry.url");
      }

      const exportedSpans = traceRequests.flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(exportedSpans).toHaveLength(1);
      expect(exportedSpans[0]!.traceId).toBe(parentSpanContext.traceId);
      expect(exportedSpans[0]!.parentSpanId).toBe(parentSpanContext.spanId);
      expect(exportedSpans[0]!.traceState).toBe("");
      expect(exportedSpans[0]!.links).toEqual([
        { traceId: linkSpanContext.traceId, spanId: linkSpanContext.spanId, traceState: "" },
      ]);

      // Live contexts, finished host spans, links, and log records remain completely untouched for Sentry/vendors.
      expect(parentSpanContext.traceState?.serialize()).toBe(PARENT_SERIALIZED);
      expect(linkSpanContext.traceState?.serialize()).toBe(LINK_SERIALIZED);
      expect(child.spanContext().traceState?.serialize()).toBe(PARENT_SERIALIZED);
      const hostFinished = hostSpans.getFinishedSpans()[0]!;
      expect(hostFinished.spanContext().traceState?.serialize()).toBe(PARENT_SERIALIZED);
      expect(hostFinished.parentSpanContext?.traceState?.serialize()).toBe(PARENT_SERIALIZED);
      expect(hostFinished.links[0]!.context.traceState?.serialize()).toBe(LINK_SERIALIZED);
      expect(hostLogs.getFinishedLogRecords()[0]!.spanContext?.traceState?.serialize()).toBe(PARENT_SERIALIZED);
    } finally {
      await Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown()]);
    }
  });

  it("drops traceState on struct.init() private span and log exports when nested under a parent carrying traceState", async () => {
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      serviceName: "checkout-api",
      environment: "production",
      contentCapture: ContentCaptureMode.EventOnly,
      observations: false,
      instrumentations: false,
    });
    try {
      const parentSpanContext = {
        traceId: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        spanId: "bbbbbbbbbbbbbbbb",
        traceFlags: TraceFlags.SAMPLED,
        isRemote: true,
        traceState: createTraceState().set("sentry.url", PARENT_URL),
      };
      const linkSpanContext = {
        traceId: "cccccccccccccccccccccccccccccccc",
        spanId: "dddddddddddddddd",
        traceFlags: TraceFlags.SAMPLED,
        isRemote: true,
        traceState: createTraceState().set("sentry.url", LINK_URL),
      };
      const parentCtx = trace.setSpanContext(ROOT_CONTEXT, parentSpanContext);
      const span = sdk
        .getTracer("struct-sdk")
        .startSpan("invoke_agent checkout", { links: [{ context: linkSpanContext }] }, parentCtx);
      sdk.getLogger("struct-sdk").emit({
        severityNumber: SeverityNumber.INFO,
        body: "event body",
        context: trace.setSpan(parentCtx, span),
      });
      span.end();

      await sdk.flush(5_000);

      const traceRequests = await sink.waitFor("/v1/traces");
      const logRequests = await sink.waitFor("/v1/logs");
      for (const req of [...traceRequests, ...logRequests]) {
        const wireText = req.body.toString("utf8");
        expect(wireText).not.toContain("LEAK");
        expect(wireText).not.toContain("sentry.url");
      }
      const exported = traceRequests.flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(exported[0]!.traceState).toBe("");
      expect(exported[0]!.links[0]!.traceState).toBe("");
      expect(span.spanContext().traceState?.serialize()).toBe(PARENT_SERIALIZED);
    } finally {
      await sdk.shutdown(5_000);
    }
  });
});

describe("structMetricReader() allowlist filtering", () => {
  async function emitMultiMeterMetrics(reader: ReturnType<typeof structMetricReader>) {
    const siblingExporter = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const provider = new MeterProvider({
      resource: HOST_RESOURCE,
      readers: [
        new PeriodicExportingMetricReader({ exporter: siblingExporter, exportIntervalMillis: 60_000 }),
        reader,
      ],
    });
    const httpMeter = provider.getMeter("@opentelemetry/instrumentation-http");
    httpMeter.createHistogram("http.server.request.duration").record(42);
    httpMeter.createCounter("http.server.active_requests").add(1);
    const billingMeter = provider.getMeter("billing");
    billingMeter.createCounter("orders.created").add(5);
    billingMeter.createCounter("orders.failed").add(1);
    const runtimeMeter = provider.getMeter("@opentelemetry/instrumentation-runtime-node");
    runtimeMeter.createHistogram("nodejs.eventloop.delay.p99").record(3);

    await provider.forceFlush();
    const siblingNames = siblingExporter
      .getMetrics()
      .flatMap((rm) => rm.scopeMetrics.flatMap((sm) => sm.metrics.map((m) => m.descriptor.name)))
      .sort();
    await provider.shutdown();
    return siblingNames;
  }

  function exportedMetricNames(): string[] {
    return sink
      .to("/v1/metrics")
      .flatMap((r) => itemsOf(decodeMetrics(r.body)))
      .map((m) => m.name)
      .sort();
  }

  it("filters by meter name (exact, wildcard, and RegExp with stateful /g flag) while leaving sibling readers untouched", async () => {
    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: { meters: ["billing", "@opentelemetry/instrumentation-h*", /instrumentation-runtime/g] },
    });
    const siblingNames = await emitMultiMeterMetrics(reader);
    expect(exportedMetricNames()).toEqual([
      "http.server.active_requests",
      "http.server.request.duration",
      "nodejs.eventloop.delay.p99",
      "orders.created",
      "orders.failed",
    ]);
    // Also verify a narrower string wildcard excludes non-matching meters.
    sink.requests.length = 0;
    const narrowReader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: { meters: ["billing", "@opentelemetry/instrumentation-runtime-*"] },
    });
    await emitMultiMeterMetrics(narrowReader);
    expect(exportedMetricNames()).toEqual(["nodejs.eventloop.delay.p99", "orders.created", "orders.failed"]);
    // Sibling reader on the same MeterProvider still receives every metric.
    expect(siblingNames).toEqual([
      "http.server.active_requests",
      "http.server.request.duration",
      "nodejs.eventloop.delay.p99",
      "orders.created",
      "orders.failed",
    ]);
  });

  it("filters by instrument name with * and ? wildcards and treats dots literally", async () => {
    const siblingExporter = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: { instruments: ["http.server.request.duration", "orders.?", "orders.f*"] },
    });
    const provider = new MeterProvider({
      resource: HOST_RESOURCE,
      readers: [
        new PeriodicExportingMetricReader({ exporter: siblingExporter, exportIntervalMillis: 60_000 }),
        reader,
      ],
    });
    const meter = provider.getMeter("billing");
    meter.createHistogram("http.server.request.duration").record(10);
    meter.createHistogram("httpXserverXrequestXduration").record(20);
    meter.createCounter("orders.1").add(1);
    meter.createCounter("orders.12").add(2);
    meter.createCounter("orders.failed").add(3);
    await provider.forceFlush();
    const siblingNames = siblingExporter
      .getMetrics()
      .flatMap((rm) => rm.scopeMetrics.flatMap((sm) => sm.metrics.map((m) => m.descriptor.name)))
      .sort();
    await provider.shutdown();

    expect(exportedMetricNames()).toEqual([
      "http.server.request.duration",
      "orders.1",
      "orders.failed",
    ]);
    expect(siblingNames).toEqual([
      "http.server.request.duration",
      "httpXserverXrequestXduration",
      "orders.1",
      "orders.12",
      "orders.failed",
    ]);
  });

  it("requires both meters and instruments to match within one rule, and unions multiple rules", async () => {
    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: [
        { meters: ["@opentelemetry/instrumentation-http"], instruments: ["http.server.request.duration"] },
        { meters: ["billing"], instruments: ["orders.created"] },
      ],
    });
    await emitMultiMeterMetrics(reader);
    expect(exportedMetricNames()).toEqual(["http.server.request.duration", "orders.created"]);
  });

  it.each([
    ["empty array", []],
    ["empty rule object", {}],
    ["empty meters array", { meters: [] }],
    ["empty instruments array", { instruments: [] }],
  ])("fails closed and sends zero HTTP requests for %s", async (_label, allow) => {
    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: allow as never,
    });
    const siblingNames = await emitMultiMeterMetrics(reader);
    expect(sink.to("/v1/metrics")).toEqual([]);
    expect(siblingNames).toHaveLength(5);
  });

  it("handles invalid, mixed-validity, or hostile allow options atomically (fail-closed) without throwing into the app", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    for (const invalidAllow of [
      null,
      42,
      { meters: ["billing", 42] },
      { instruments: ["orders.created", null] },
      { meters: "billing" },
      [{ meters: ["billing"] }, null],
      [{ meters: ["billing"] }, { instruments: [123] }],
    ]) {
      const reader = structMetricReader({
        ingestKey: "pk-test",
        endpoint: sink.endpoint,
        allow: invalidAllow as never,
      });
      const siblingNames = await emitMultiMeterMetrics(reader);
      expect(sink.to("/v1/metrics")).toEqual([]);
      expect(siblingNames).toHaveLength(5);
    }
    expect(warn).toHaveBeenCalled();

    const hostileOptions = Object.defineProperty(
      { ingestKey: "pk-test", endpoint: sink.endpoint },
      "allow",
      { get() { throw new Error("hostile allow getter"); }, enumerable: true }
    );
    const hostileReader = structMetricReader(hostileOptions as never);
    const siblingNames = await emitMultiMeterMetrics(hostileReader);
    expect(sink.to("/v1/metrics")).toEqual([]);
    expect(siblingNames).toHaveLength(5);
  });

  it("matches full meter names strictly (rejecting trailing newline) while leaving sibling readers untouched", async () => {
    const siblingExporter = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: { meters: ["billing"] },
    });
    const provider = new MeterProvider({
      resource: HOST_RESOURCE,
      readers: [
        new PeriodicExportingMetricReader({ exporter: siblingExporter, exportIntervalMillis: 60_000 }),
        reader,
      ],
    });
    provider.getMeter("billing\n").createCounter("orders.created").add(1);
    await provider.forceFlush();
    const siblingNames = siblingExporter
      .getMetrics()
      .flatMap((rm) => rm.scopeMetrics.flatMap((sm) => sm.metrics.map((m) => m.descriptor.name)));
    await provider.shutdown();

    expect(sink.to("/v1/metrics")).toEqual([]);
    expect(siblingNames).toEqual(["orders.created"]);
  });

  it("clones caller RegExp subclasses so throwing test/exec overrides never run during collection", async () => {
    let overrideCalled = false;
    class HostileRegExp extends RegExp {
      override exec(): RegExpExecArray | null {
        overrideCalled = true;
        throw new Error("hostile exec boom");
      }
      override test(): boolean {
        overrideCalled = true;
        throw new Error("hostile test boom");
      }
    }

    const reader = structMetricReader({
      ingestKey: "pk-test",
      endpoint: sink.endpoint,
      allow: { meters: [new HostileRegExp("^billing$")] },
    });
    const siblingNames = await emitMultiMeterMetrics(reader);
    expect(overrideCalled).toBe(false);
    expect(exportedMetricNames()).toEqual(["orders.created", "orders.failed"]);
    expect(siblingNames).toHaveLength(5);
  });
});
