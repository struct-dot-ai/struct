/**
 * A factory whose exporter can't be built still returns a working processor or reader, which
 * does nothing, and never throws into the app's OpenTelemetry setup.
 *
 * `createOtlpHttpExportDelegate` throws here, as an exporter constructor validating its
 * configuration can. The factories catch it in `safe()` and warn once per site.
 */
import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { BasicTracerProvider } from "@opentelemetry/sdk-trace-base";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../src/otel-bindings.cjs", async (importOriginal) => {
  const { default: actual } = await importOriginal<typeof import("../../src/otel-bindings.cjs")>();
  return {
    default: {
      ...actual,
      nodeHttp: {
        ...actual.nodeHttp,
        createOtlpHttpExportDelegate: () => {
          throw new Error("test: export delegate boom");
        },
      },
    },
  };
});

import { firstFailureLogged } from "../../src/core.js";
import { STRUCT_IDENTITY_SLOT } from "../../src/exporters.js";
import {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "../../src/otel-factories.js";

afterEach(() => {
  vi.restoreAllMocks();
  firstFailureLogged.clear();
});

describe("a factory whose exporter throws while it is built", () => {
  it("returns a processor or reader that the app's providers can use, and warns once per factory", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const options = { ingestKey: "pk-test", endpoint: "http://127.0.0.1:9" };
    let spans!: ReturnType<typeof structSpanProcessor>;
    let logs!: ReturnType<typeof structLogRecordProcessor>;
    let reader!: ReturnType<typeof structMetricReader>;
    expect(() => {
      spans = structSpanProcessor(options);
      logs = structLogRecordProcessor(options);
      reader = structMetricReader(options);
    }).not.toThrow();

    const resource = resourceFromAttributes({ "service.name": "host-app" });
    const tracerProvider = new BasicTracerProvider({ resource, spanProcessors: [spans] });
    const loggerProvider = new LoggerProvider({ resource, processors: [logs] });
    const meterProvider = new MeterProvider({ resource, readers: [reader] });
    tracerProvider.getTracer("app").startSpan("still traced by the host").end();
    loggerProvider.getLogger("app").emit({ body: "still logged" });
    meterProvider.getMeter("app").createCounter("orders").add(1);
    await expect(tracerProvider.forceFlush()).resolves.toBeUndefined();
    await expect(loggerProvider.forceFlush()).resolves.toBeUndefined();
    await expect(meterProvider.forceFlush()).resolves.toBeUndefined();
    await tracerProvider.shutdown();
    await loggerProvider.shutdown();
    await meterProvider.shutdown();

    const sites = warn.mock.calls.map((c) => String(c[0]));
    expect(sites).toEqual([
      "[struct-sdk] Struct SDK suppressed exception at otel.span_processor.create",
      "[struct-sdk] Struct SDK suppressed exception at otel.log_processor.create",
      "[struct-sdk] Struct SDK suppressed exception at otel.metric_reader.create",
    ]);

    // Repeated failed construction attaches no identity slot and leaves no global listener state.
    for (let i = 0; i < 5; i++) {
      const sp = structSpanProcessor(options);
      const lp = structLogRecordProcessor(options);
      const mr = structMetricReader(options);
      expect((sp as unknown as Record<symbol, unknown>)[STRUCT_IDENTITY_SLOT]).toBeUndefined();
      expect((lp as unknown as Record<symbol, unknown>)[STRUCT_IDENTITY_SLOT]).toBeUndefined();
      expect((mr as unknown as Record<symbol, unknown>)[STRUCT_IDENTITY_SLOT]).toBeUndefined();
      await Promise.all([sp.shutdown(), lp.shutdown(), mr.shutdown()]);
    }
  });
});
