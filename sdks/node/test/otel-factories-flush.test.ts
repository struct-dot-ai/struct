/**
 * Struct's factories join struct.flush() and the per-request flush on Vercel.
 * Each factory registers its component with a role:
 * `span`, `log`, `metric`. struct.flush() flushes every role; the per-request flush skips
 * `span`, which @vercel/otel flushes with the app's other span processors.
 */
import { SeverityNumber } from "@opentelemetry/api-logs";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { BasicTracerProvider, type SpanProcessor } from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import {
  VERCEL_REQUEST_CONTEXT,
  enableRequestFlush,
  registeredRoleForTests,
  registeredRolesForTests,
  resetFlushablesForTests,
} from "../src/flush.js";
import {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "../src/otel-factories.js";
import { decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const HOST_RESOURCE = resourceFromAttributes({ "service.name": "checkout-web" });

type WaitUntilArg = Promise<unknown> | (() => Promise<unknown>);

/** Starts a Vercel request, installed the way Vercel's runtime does; returns what it schedules. */
function vercelRequest(): WaitUntilArg[] {
  const scheduled: WaitUntilArg[] = [];
  const context = { waitUntil: (arg: WaitUntilArg) => void scheduled.push(arg) };
  (globalThis as Record<symbol, unknown>)[VERCEL_REQUEST_CONTEXT] = { get: () => context };
  return scheduled;
}

/** The app's providers with Struct's three components, never registered globally. */
function hostProviders(endpoint: string) {
  const options = { ingestKey: "pk-test", endpoint };
  const spans = structSpanProcessor(options);
  const logs = structLogRecordProcessor(options);
  const reader = structMetricReader(options);
  const tracerProvider = new BasicTracerProvider({ resource: HOST_RESOURCE, spanProcessors: [spans] });
  const loggerProvider = new LoggerProvider({ resource: HOST_RESOURCE, processors: [logs] });
  const meterProvider = new MeterProvider({ resource: HOST_RESOURCE, readers: [reader] });
  return {
    spans,
    logs,
    reader,
    tracer: tracerProvider.getTracer("checkout"),
    logger: loggerProvider.getLogger("checkout"),
    meter: meterProvider.getMeter("checkout"),
    shutdown: () =>
      Promise.all([tracerProvider.shutdown(), loggerProvider.shutdown(), meterProvider.shutdown()]).then(
        () => undefined
      ),
  };
}

let sink: OtlpSink;

beforeEach(async () => {
  sink = await OtlpSink.start();
  vi.stubEnv("STRUCT_INGEST_KEY", undefined);
  vi.stubEnv("STRUCT_INGEST_URL", undefined);
  resetFlushablesForTests();
});

afterEach(async () => {
  delete (globalThis as Record<symbol, unknown>)[VERCEL_REQUEST_CONTEXT];
  resetFlushablesForTests();
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
  await sink.close();
});

describe("Struct's factories join the flush registry", () => {
  it("register the span processor, log processor and metric reader with their roles", async () => {
    const host = hostProviders(sink.endpoint);
    expect(registeredRolesForTests().sort()).toEqual(["log", "metric", "span"]);
    expect(registeredRoleForTests(host.spans)).toBe("span");
    expect(registeredRoleForTests(host.logs)).toBe("log");
    expect(registeredRoleForTests(host.reader)).toBe("metric");
    await host.shutdown();
  });

  it("register nothing when they have no ingest key", () => {
    vi.spyOn(console, "warn").mockImplementation(() => {});
    for (const component of [structSpanProcessor({}), structLogRecordProcessor({}), structMetricReader({})]) {
      expect(registeredRoleForTests(component)).toBeUndefined();
    }
  });

  it("struct.flush() flushes all three and exports what they hold", async () => {
    const host = hostProviders(sink.endpoint);
    const flushes = [
      vi.spyOn(host.spans, "forceFlush"),
      vi.spyOn(host.logs, "forceFlush"),
      vi.spyOn(host.reader, "forceFlush"),
    ];

    host.tracer.startSpan("charge card").end();
    host.logger.emit({ severityNumber: SeverityNumber.WARN, body: "card declined" });
    host.meter.createCounter("orders").add(1);
    await new StructSDK().flush(5_000);

    for (const flush of flushes) expect(flush).toHaveBeenCalledTimes(1);
    expect(sink.to("/v1/traces").length).toBeGreaterThan(0);
    expect(sink.to("/v1/logs").length).toBeGreaterThan(0);
    expect(sink.to("/v1/metrics").length).toBeGreaterThan(0);
    await host.shutdown();
  });

  it("schedule the per-request flush from a span or a log record, and it skips the span processor", async () => {
    enableRequestFlush("1");
    const host = hostProviders(sink.endpoint);
    const spanFlush = vi.spyOn(host.spans as SpanProcessor, "forceFlush");
    const logFlush = vi.spyOn(host.logs, "forceFlush");
    const metricFlush = vi.spyOn(host.reader, "forceFlush");

    // A request whose first Struct signal is a span, then one whose first is a log record.
    const spanRequest = vercelRequest();
    host.tracer.startSpan("GET /checkout").end();
    host.tracer.startSpan("SELECT orders").end();
    expect(spanRequest).toHaveLength(1);
    const logRequest = vercelRequest();
    host.logger.emit({ severityNumber: SeverityNumber.INFO, body: "order placed" });
    expect(logRequest).toHaveLength(1);

    await (spanRequest[0] as () => Promise<unknown>)();
    expect(spanFlush).not.toHaveBeenCalled();
    expect(logFlush).toHaveBeenCalledTimes(1);
    expect(metricFlush).toHaveBeenCalledTimes(1);
    await host.shutdown();
  });

  it("schedule nothing without withStruct's marker", async () => {
    const host = hostProviders(sink.endpoint);
    const scheduled = vercelRequest();
    host.tracer.startSpan("GET /checkout").end();
    host.logger.emit({ severityNumber: SeverityNumber.INFO, body: "order placed" });
    expect(scheduled).toHaveLength(0);
    await host.shutdown();
  });

  it("leave the registry when the app's providers shut them down", async () => {
    const host = hostProviders(sink.endpoint);
    const spanFlush = vi.spyOn(host.spans, "forceFlush");
    await host.shutdown();
    for (const component of [host.spans, host.logs, host.reader]) {
      expect(registeredRoleForTests(component)).toBeUndefined();
    }
    expect(registeredRolesForTests()).toEqual([]);
    await expect(new StructSDK().flush(1_000)).resolves.toBeUndefined();
    expect(spanFlush).not.toHaveBeenCalled();
  });
});

describe("Struct's span processor flushed at the end of a Vercel request (cap at 2 s)", () => {
  const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));
  const traceNames = (): string[] =>
    sink.to("/v1/traces").flatMap((request) => itemsOf(decodeTraces(request.body)).map((span) => String(span.name)));
  async function until(condition: () => boolean, timeoutMs: number): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (!condition()) {
      if (Date.now() > deadline) throw new Error("condition not met in time");
      await sleep(50);
    }
  }

  it(
    "waits at most 2 s with withStruct's marker on and ingest never answering; outside a request it waits for the export; the held spans still export once ingest answers",
    async () => {
      enableRequestFlush("1");
      const spans = structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint });
      const provider = new BasicTracerProvider({ resource: HOST_RESOURCE, spanProcessors: [spans] });
      const tracer = provider.getTracer("checkout");
      try {
        // Outside a Vercel request nothing changes: the app's flush waits for the export.
        const releaseOutside = sink.hold("/v1/traces");
        tracer.startSpan("outside").end();
        setTimeout(releaseOutside, 2_600);
        const outsideStart = Date.now();
        await provider.forceFlush();
        expect(Date.now() - outsideStart).toBeGreaterThanOrEqual(2_500);

        // At the end of a Vercel request, ingest a black hole: every attempt is held.
        const releases = Array.from({ length: 6 }, () => sink.hold("/v1/traces"));
        vercelRequest();
        tracer.startSpan("in-request").end();
        const capStart = Date.now();
        await provider.forceFlush(); // as @vercel/otel does in waitUntil after the response
        const capped = Date.now() - capStart;
        expect(capped).toBeGreaterThanOrEqual(1_900);
        expect(capped).toBeLessThan(2_600);

        // The capped flush returned while that export was still on the wire, unanswered.
        const inRequest = () =>
          sink.to("/v1/traces").filter((request) =>
            itemsOf(decodeTraces(request.body)).some((span) => String(span.name) === "in-request")
          );
        expect(inRequest()).toHaveLength(1);
        expect(inRequest()[0]!.answeredAt).toBeUndefined();

        // Ingest answers again: the same attempt gets its answer and the export completes (the span
        // is not sent again), and later spans export too.
        for (const release of releases) release();
        await until(() => inRequest()[0]?.answeredAt !== undefined, 5_000);
        await sleep(500);
        expect(inRequest()).toHaveLength(1);
        tracer.startSpan("later").end();
        await provider.forceFlush();
        await until(() => traceNames().includes("later"), 5_000);
      } finally {
        await provider.shutdown();
      }
    },
    40_000
  );
});
