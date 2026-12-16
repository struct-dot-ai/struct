/**
 * `struct.init({ tracerProvider, loggerProvider })`: Struct's agent, tool and model spans start
 * on the app's own providers, so they reach exactly the app's configured destinations, under the
 * app's sampler and resource, and Struct builds no conventional provider of its own. The app's
 * provider here has two OTLP destinations: its vendor's exporter and Struct's span processor.
 * A real OpenAI client makes each Responses call, with only its HTTP response faked.
 */
import { context, trace } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { OTLPLogExporter } from "@opentelemetry/exporter-logs-otlp-proto";
import { OTLPTraceExporter } from "@opentelemetry/exporter-trace-otlp-proto";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { BatchLogRecordProcessor, LoggerProvider } from "@opentelemetry/sdk-logs";
import {
  AggregationTemporality,
  InMemoryMetricExporter,
  MeterProvider,
  PeriodicExportingMetricReader,
} from "@opentelemetry/sdk-metrics";
import { AlwaysOffSampler, BatchSpanProcessor } from "@opentelemetry/sdk-trace-base";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import { ContentCaptureMode } from "../../src/content-capture.js";
import { StructSDK } from "../../src/core.js";
import {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "../../src/index.js";
import { patch, unpatch } from "../../src/integrations/openai.js";
import { makeOpenAIClient, responsesApiBody } from "../helpers/mock-openai.js";
import {
  decodeLogs,
  decodeMetrics,
  decodeTraces,
  itemsOf,
  OtlpSink,
  type DecodedSpan,
} from "../helpers/otlp-sink.js";

const CONTENT_KEYS = [
  "gen_ai.input.messages",
  "gen_ai.output.messages",
  "gen_ai.system_instructions",
  "gen_ai.tool.definitions",
  "gen_ai.tool.call.result",
  "gen_ai.tool.call.arguments",
];

let vendor: OtlpSink;
let structDestination: OtlpSink;
let structIngest: OtlpSink;
const contextManager = new AsyncLocalStorageContextManager();

beforeAll(() => {
  contextManager.enable();
  context.setGlobalContextManager(contextManager);
});

afterAll(() => {
  context.disable();
});

beforeEach(async () => {
  [vendor, structDestination, structIngest] = await Promise.all([OtlpSink.start(), OtlpSink.start(), OtlpSink.start()]);
});

afterEach(async () => {
  await unpatch();
  await Promise.all([vendor.close(), structDestination.close(), structIngest.close()]);
});

function appProvider(options: { sampler?: AlwaysOffSampler } = {}): NodeTracerProvider {
  return new NodeTracerProvider({
    resource: resourceFromAttributes({ "service.name": "checkout-api", "deployment.environment.name": "production" }),
    ...options,
    spanProcessors: [
      new BatchSpanProcessor(new OTLPTraceExporter({ url: `${vendor.endpoint}/v1/traces` })),
      structSpanProcessor({ ingestKey: "pk-destination", endpoint: structDestination.endpoint }),
    ],
  });
}

function spansAt(sink: OtlpSink): Array<DecodedSpan & { resource: Record<string, unknown> }> {
  return sink.to("/v1/traces").flatMap((request) =>
    decodeTraces(request.body).flatMap((batch) => batch.items.map((span) => ({ ...span, resource: batch.resource })))
  );
}

async function initShared(tracerProvider: NodeTracerProvider, extra: Record<string, unknown> = {}): Promise<StructSDK> {
  const struct = new StructSDK();
  struct.init({ ingestKey: "pk-test", endpoint: structIngest.endpoint, serviceName: "checkout-api", tracerProvider, ...extra });
  await struct.ready;
  await patch(struct);
  return struct;
}

describe("struct.init({ tracerProvider }) shares the app's OpenTelemetry", () => {
  it("sends the agent, tool and chat spans through the app's provider only, to every destination it has", async () => {
    const provider = appProvider();
    const struct = await initShared(provider);
    expect(struct.contentCapture).toBe(ContentCaptureMode.None);

    const client = makeOpenAIClient({
      body: responsesApiBody({ usage: { input_tokens: 12, output_tokens: 3, total_tokens: 15, input_tokens_details: { cached_tokens: 0 } } }),
    });
    const tracer = provider.getTracer("checkout");
    await tracer.startActiveSpan("POST /checkout", async (request) => {
      await struct.agent({ name: "triage", sessionId: "s-1", metadata: { tenant: "acme" } }, async () => {
        await client.responses.create({ model: "gpt-5.5", input: "classify this secret order", instructions: "be terse" });
        await struct.tool({ name: "lookup" }, async () => ({ order: "secret-order-body" }));
      });
      request.end();
    });
    await struct.shutdown(5_000);
    await provider.forceFlush();

    const atVendor = spansAt(vendor);
    const atStruct = spansAt(structDestination);
    const identity = (spans: DecodedSpan[]) =>
      spans.map((s) => [s.name, s.traceId, s.spanId, s.parentSpanId]).sort();
    expect(identity(atVendor)).toEqual(identity(atStruct));

    const byName = (name: string) => atVendor.filter((s) => s.name === name);
    const [request] = byName("POST /checkout");
    const [agent] = byName("invoke_agent triage");
    const [chat] = byName("chat gpt-5.5");
    const [tool] = byName("execute_tool lookup");
    expect([request, agent, chat, tool].every(Boolean)).toBe(true);
    expect(atVendor).toHaveLength(4);
    expect(agent!.parentSpanId).toBe(request!.spanId);
    expect(chat!.parentSpanId).toBe(agent!.spanId);
    expect(tool!.parentSpanId).toBe(agent!.spanId);
    for (const span of [agent, chat, tool]) expect(span!.traceId).toBe(request!.traceId);

    // Usage once, on the chat span; the app's resource on every span; no content anywhere.
    expect(atVendor.map((s) => s.attributes["gen_ai.usage.input_tokens"]).filter((v) => v !== undefined)).toEqual([12]);
    expect(atVendor.map((s) => s.attributes["gen_ai.usage.output_tokens"]).filter((v) => v !== undefined)).toEqual([3]);
    for (const span of atVendor) {
      expect(span.resource["service.name"]).toBe("checkout-api");
      expect(span.resource["deployment.environment.name"]).toBe("production");
      for (const key of CONTENT_KEYS) expect(span.attributes[key]).toBeUndefined();
    }
    expect(JSON.stringify(atVendor)).not.toContain("secret");
    expect(chat!.attributes["struct.metadata.tenant"]).toBe("acme");
    expect(tool!.attributes["struct.metadata.tenant"]).toBe("acme");

    // Struct's own ingest receives no conventional signal: no private provider exists.
    expect(structIngest.requests).toHaveLength(0);
    expect((struct as unknown as { _tracerProvider?: unknown })._tracerProvider).toBeUndefined();
    expect((struct as unknown as { _loggerProvider?: unknown })._loggerProvider).toBeUndefined();
    await provider.shutdown();
  });

  it("follows the app's sampler: a dropped trace reaches no destination", async () => {
    const provider = appProvider({ sampler: new AlwaysOffSampler() });
    const struct = await initShared(provider);
    const client = makeOpenAIClient();
    await struct.agent({ name: "triage" }, () => client.responses.create({ model: "gpt-5.5", input: "x" }));
    await struct.shutdown(5_000);
    await provider.forceFlush();
    expect(spansAt(vendor)).toHaveLength(0);
    expect(spansAt(structDestination)).toHaveLength(0);
    expect(structIngest.requests).toHaveLength(0);
    await provider.shutdown();
  });

  it("puts no exception text on shared spans by default", async () => {
    const provider = appProvider();
    const struct = await initShared(provider);
    const client = makeOpenAIClient({ status: 500 });
    await expect(
      struct.agent({ name: "triage" }, async () => {
        await client.responses.create({ model: "gpt-5.5", input: "x" }).catch(() => undefined);
        throw new Error("customer secret in message");
      })
    ).rejects.toThrow("customer secret in message");
    await struct.shutdown(5_000);
    await provider.forceFlush();
    const spans = spansAt(vendor);
    expect(spans.map((s) => s.name).sort()).toEqual(["chat gpt-5.5", "invoke_agent triage"]);
    expect(JSON.stringify(spans)).not.toMatch(/secret|boom/);
    for (const span of spans) expect(span.attributes["error.type"]).toBeDefined();
    await provider.shutdown();
  });

  for (const extra of [{}, { contentCapture: ContentCaptureMode.EventOnly }, { captureContent: true }]) {
    const label = "contentCapture" in extra ? extra.contentCapture : "captureContent" in extra ? "captureContent:true" : "default";
    it(`sends GenAI events to the app's logger provider only when content capture is explicitly enabled (${label})`, async () => {
      const appLogs = await OtlpSink.start();
      const provider = appProvider();
      const loggerProvider = new LoggerProvider({
        resource: resourceFromAttributes({ "service.name": "checkout-api" }),
        processors: [new BatchLogRecordProcessor({ exporter: new OTLPLogExporter({ url: `${appLogs.endpoint}/v1/logs` }) })],
      });
      try {
        const struct = await initShared(provider, { loggerProvider, ...extra });
        await struct.agent({ name: "triage" }, () => makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" }));
        await struct.shutdown(5_000);
        await loggerProvider.forceFlush();
        const logs = appLogs.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body)));
        if (label === "default") expect(logs).toHaveLength(0);
        else expect(logs.map((l) => l.attributes["event.name"])).toEqual(expect.arrayContaining(["gen_ai.user.message", "gen_ai.choice"]));
        expect(structIngest.to("/v1/logs")).toHaveLength(0);
      } finally {
        await Promise.all([provider.shutdown(), loggerProvider.shutdown()]);
        await appLogs.close();
      }
    });
  }

  it("keeps Observations health on Struct's private logger, built only when first used", async () => {
    const provider = appProvider();
    const loggerProvider = new LoggerProvider({ processors: [] });
    const struct = await initShared(provider, { loggerProvider });
    expect((struct as unknown as { _loggerProvider?: unknown })._loggerProvider).toBeUndefined();
    const health = (struct as unknown as { _healthLogger(): { emit(r: object): void } })._healthLogger();
    health.emit({ eventName: "struct.observations.health", attributes: { "struct.observations.reason": "stopped" } });
    await struct.flush(5_000);
    const logs = structIngest.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body)));
    expect(logs.map((l) => l.eventName)).toEqual(["struct.observations.health"]);
    expect(structIngest.to("/v1/logs")[0]!.headers["x-struct-ingest-key"]).toBe("pk-test");
    await struct.shutdown(5_000);
    await provider.forceFlush();
    expect(vendor.to("/v1/logs")).toHaveLength(0);
    expect(structDestination.to("/v1/logs")).toHaveLength(0);
    await provider.shutdown();
  });

  it("never flushes or shuts down the app's provider, and keeps working after the app's shutdown", async () => {
    const provider = appProvider();
    const struct = await initShared(provider);
    await struct.flush(5_000);
    await struct.shutdown(5_000);
    provider.getTracer("checkout").startSpan("after Struct shutdown").end();
    await expect(struct.agent({ name: "after" }, () => struct.tool({ name: "after" }, () => 11))).resolves.toBe(11);
    await provider.forceFlush();
    for (const destination of [vendor, structDestination]) {
      expect(spansAt(destination).map((s) => s.name).sort()).toEqual(["after Struct shutdown", "execute_tool after", "invoke_agent after"]);
    }
    expect(spansAt(structIngest)).toEqual([]);

    const second = await initShared(appProvider());
    const shutDown = appProvider();
    const third = new StructSDK();
    third.init({ ingestKey: "pk-test", endpoint: structIngest.endpoint, tracerProvider: shutDown });
    await shutDown.shutdown();
    await expect(third.agent({ name: "late" }, async () => 7)).resolves.toBe(7);
    await Promise.all([second.shutdown(5_000), third.shutdown(5_000), provider.shutdown()]);
  });

  it("records one chat span per call when a second SDK instance attaches to the same provider", async () => {
    const provider = appProvider();
    const first = await initShared(provider);
    const second = await initShared(provider);
    await second.agent({ name: "triage" }, () => makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "x" }));
    await Promise.all([first.shutdown(5_000), second.shutdown(5_000)]);
    await provider.forceFlush();
    expect(spansAt(vendor).filter((s) => s.name.startsWith("chat "))).toHaveLength(1);
    expect(spansAt(structDestination).filter((s) => s.name.startsWith("chat "))).toHaveLength(1);
    await provider.shutdown();
  });

  it.each(["agent", "tool"] as const)("runs %s once if the app's tracer cannot be acquired", async (operation) => {
    const provider = appProvider();
    const getTracer = provider.getTracer.bind(provider);
    let attempts = 0;
    provider.getTracer = (name, version, options) => {
      if (name !== "struct-sdk") return getTracer(name, version, options);
      attempts++;
      throw new Error("tracer unavailable");
    };
    const struct = await initShared(provider);
    try {
      const result = { answer: 7 };
      const failure = new Error("app callback failed");
      let calls = 0;
      expect(struct.initialized).toBe(true);
      await expect(struct[operation]({ name: "inspect" }, () => {
        calls++;
        return result;
      })).resolves.toBe(result);
      await expect(struct[operation]({ name: "inspect" }, async () => {
        calls++;
        throw failure;
      })).rejects.toBe(failure);
      expect(calls).toBe(2);
      expect(attempts).toBe(2);
      await struct.flush();
      await provider.forceFlush();
      expect([vendor, structDestination, structIngest].flatMap(spansAt)).toEqual([]);
    } finally {
      await struct.shutdown();
      await provider.shutdown();
    }
  });

  it("leaves the SDK disabled for an invalid tracerProvider, loggerProvider, or meterProvider", async () => {
    for (const options of [{ tracerProvider: {} }, { loggerProvider: {} }, { meterProvider: {} }]) {
      const struct = new StructSDK();
      struct.init({ ingestKey: "pk-test", endpoint: structIngest.endpoint, ...(options as object) });
      expect(struct.initialized).toBe(false);
    }
    expect(trace.getTracerProvider()).toBeDefined();
  });

  it("supports loggerProvider alone without tracerProvider", async () => {
    const appLogs = await OtlpSink.start();
    const loggerProvider = new LoggerProvider({
      resource: resourceFromAttributes({ "service.name": "checkout-api" }),
      processors: [
        new BatchLogRecordProcessor({ exporter: new OTLPLogExporter({ url: `${appLogs.endpoint}/v1/logs` }) }),
      ],
    });
    const struct = new StructSDK();
    try {
      struct.init({
        ingestKey: "pk-test",
        endpoint: structIngest.endpoint,
        serviceName: "checkout-api",
        environment: "production",
        contentCapture: ContentCaptureMode.EventOnly,
        loggerProvider,
      });
      await struct.ready;
      await patch(struct);
      expect(struct.initialized).toBe(true);
      expect((struct as unknown as { _tracerProvider?: unknown })._tracerProvider).toBeDefined();
      expect((struct as unknown as { _loggerProvider?: unknown })._loggerProvider).toBeUndefined();

      await struct.agent({ name: "triage" }, () =>
        makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" })
      );

      // Observations health still goes only to Struct's lazy private logger, never the app's loggerProvider.
      const health = (struct as unknown as { _healthLogger(): { emit(r: object): void } })._healthLogger();
      health.emit({ eventName: "struct.observations.health", attributes: { "struct.observations.reason": "stopped" } });

      await struct.shutdown(5_000);
      await loggerProvider.forceFlush();

      // Spans went through Struct's private tracer provider with serviceName/environment.
      const structSpans = spansAt(structIngest);
      expect(structSpans.map((s) => s.name).sort()).toEqual(["chat gpt-5.5", "invoke_agent triage"]);
      for (const span of structSpans) {
        expect(span.resource["service.name"]).toBe("checkout-api");
        expect(span.resource["deployment.environment"]).toBe("production");
      }

      // GenAI events went through the app's loggerProvider; health stayed on Struct's private logger.
      const appLogItems = appLogs.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body)));
      expect(appLogItems.map((l) => l.attributes["event.name"])).toEqual(
        expect.arrayContaining(["gen_ai.user.message", "gen_ai.choice"])
      );
      expect(appLogItems.some((l) => l.eventName === "struct.observations.health")).toBe(false);

      const structLogItems = structIngest.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body)));
      expect(structLogItems.map((l) => l.eventName)).toEqual(["struct.observations.health"]);

      // Shutting down Struct did not shut down the app's loggerProvider.
      loggerProvider.getLogger("app").emit({ body: "after struct shutdown" });
      await loggerProvider.forceFlush();
      expect(appLogs.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((l) => l.body)).toContain(
        "after struct shutdown"
      );
    } finally {
      await loggerProvider.shutdown();
      await appLogs.close();
    }
  });

  it("supports meterProvider alone without shutting it down", async () => {
    const appMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const meterProvider = new MeterProvider({
      readers: [
        new PeriodicExportingMetricReader({ exporter: appMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader({ ingestKey: "pk-destination", endpoint: structDestination.endpoint }),
      ],
    });
    const struct = new StructSDK();
    try {
      struct.init({
        ingestKey: "pk-test",
        endpoint: structIngest.endpoint,
        serviceName: "billing-api",
        environment: "staging",
        meterProvider,
      });
      await struct.ready;
      expect(struct.initialized).toBe(true);

      // Private tracer + logger still work when only meterProvider is supplied.
      await struct.agent({ name: "invoice" }, () => 42);
      struct.getMeter("billing").createCounter("invoices.created").add(3);

      await struct.shutdown(5_000);
      // Shutting down Struct must not shut down the app's meterProvider.
      meterProvider.getMeter("billing").createCounter("invoices.after_shutdown").add(1);
      await meterProvider.forceFlush();

      expect(spansAt(structIngest).map((s) => s.name)).toEqual(["invoke_agent invoice"]);
      const exportedBatches = structDestination.to("/v1/metrics").flatMap((r) => decodeMetrics(r.body));
      const exportedNames = exportedBatches.flatMap((b) => b.items.map((m) => m.name));
      expect(exportedNames).toEqual(expect.arrayContaining(["invoices.created", "invoices.after_shutdown"]));
      for (const batch of exportedBatches) {
        expect(batch.resource["service.name"]).toBe("billing-api");
        expect(batch.resource["deployment.environment.name"]).toBe("staging");
        expect(batch.resource["deployment.environment"]).toBe("staging");
      }
      // App's own reader still received metrics with its untouched resource.
      expect(appMetrics.getMetrics().length).toBeGreaterThan(0);
      expect(appMetrics.getMetrics()[0]!.resource.attributes["deployment.environment"]).toBeUndefined();
    } finally {
      await meterProvider.shutdown();
    }
  });

  it("honors serviceName, serviceVersion, and environment on Struct exports when providers are supplied without mutating host resources", async () => {
    // Host providers created with defaultResource() (service.name = "unknown_service:node", no environment).
    const vendorLogs = await OtlpSink.start();
    const vendorMetrics = new InMemoryMetricExporter(AggregationTemporality.CUMULATIVE);
    const tracerProvider = new NodeTracerProvider({
      spanProcessors: [
        new BatchSpanProcessor(new OTLPTraceExporter({ url: `${vendor.endpoint}/v1/traces` })),
        structSpanProcessor({ ingestKey: "pk-destination", endpoint: structDestination.endpoint }),
      ],
    });
    const loggerProvider = new LoggerProvider({
      processors: [
        new BatchLogRecordProcessor({ exporter: new OTLPLogExporter({ url: `${vendorLogs.endpoint}/v1/logs` }) }),
        structLogRecordProcessor({ ingestKey: "pk-destination", endpoint: structDestination.endpoint }),
      ],
    });
    const meterProvider = new MeterProvider({
      readers: [
        new PeriodicExportingMetricReader({ exporter: vendorMetrics, exportIntervalMillis: 60_000 }),
        structMetricReader({ ingestKey: "pk-destination", endpoint: structDestination.endpoint }),
      ],
    });
    const struct = new StructSDK();
    try {
      struct.init({
        ingestKey: "pk-test",
        endpoint: structIngest.endpoint,
        serviceName: "tpc-api",
        serviceVersion: "2.4.0",
        environment: "production",
        contentCapture: ContentCaptureMode.EventOnly,
        tracerProvider,
        loggerProvider,
        meterProvider,
      });
      await struct.ready;
      await patch(struct);

      await struct.agent({ name: "assistant" }, () =>
        makeOpenAIClient().responses.create({ model: "gpt-5.5", input: "hello" })
      );
      meterProvider.getMeter("tpc").createCounter("requests").add(1);

      // Flush app providers AFTER struct.shutdown() — buffered telemetry must still honor init()'s identity.
      await struct.shutdown(5_000);
      await Promise.all([
        tracerProvider.forceFlush(),
        loggerProvider.forceFlush(),
        meterProvider.forceFlush(),
      ]);

      // Struct receives service.name, service.version, and deployment.environment(.name) on all three signals.
      const structTraceBatches = structDestination.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(structTraceBatches.length).toBeGreaterThan(0);
      for (const batch of structTraceBatches) {
        expect(batch.resource["service.name"]).toBe("tpc-api");
        expect(batch.resource["service.version"]).toBe("2.4.0");
        expect(batch.resource["deployment.environment.name"]).toBe("production");
        expect(batch.resource["deployment.environment"]).toBe("production");
      }

      const structLogBatches = structDestination.to("/v1/logs").flatMap((r) => decodeLogs(r.body));
      expect(structLogBatches.length).toBeGreaterThan(0);
      for (const batch of structLogBatches) {
        expect(batch.resource["service.name"]).toBe("tpc-api");
        expect(batch.resource["service.version"]).toBe("2.4.0");
        expect(batch.resource["deployment.environment.name"]).toBe("production");
        expect(batch.resource["deployment.environment"]).toBe("production");
      }

      const structMetricBatches = structDestination.to("/v1/metrics").flatMap((r) => decodeMetrics(r.body));
      expect(structMetricBatches.length).toBeGreaterThan(0);
      for (const batch of structMetricBatches) {
        expect(batch.resource["service.name"]).toBe("tpc-api");
        expect(batch.resource["service.version"]).toBe("2.4.0");
        expect(batch.resource["deployment.environment.name"]).toBe("production");
        expect(batch.resource["deployment.environment"]).toBe("production");
      }

      // Vendor exporters still see the host's untouched defaultResource (never mutated).
      const vendorTraceBatches = vendor.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(vendorTraceBatches[0]!.resource["service.name"]).not.toBe("tpc-api");
      expect(vendorTraceBatches[0]!.resource["deployment.environment"]).toBeUndefined();
      const vendorLogBatches = vendorLogs.to("/v1/logs").flatMap((r) => decodeLogs(r.body));
      expect(vendorLogBatches[0]!.resource["service.name"]).not.toBe("tpc-api");
      expect(vendorMetrics.getMetrics()[0]!.resource.attributes["service.name"]).not.toBe("tpc-api");
    } finally {
      await Promise.all([
        tracerProvider.shutdown(),
        loggerProvider.shutdown(),
        meterProvider.shutdown(),
      ]);
      await vendorLogs.close();
    }
  });

  it.each(["A-then-B", "B-then-A"] as const)(
    "isolates export resource identity per supplied provider across two SDK instances (%s), preserves explicit factory overrides, and leaves unrelated factories untouched",
    async (order) => {
      const [sinkA, sinkB, sinkUnrelated] = await Promise.all([
        OtlpSink.start(),
        OtlpSink.start(),
        OtlpSink.start(),
      ]);
      // Even when providers share one Resource instance, identity binds per provider, never globally.
      const sharedHostResource = resourceFromAttributes({
        "service.name": "shared-host",
        "deployment.environment.name": "host-env",
      });
      // Wrap A's span processor to prove user-wrapped scrubbing processors still inherit provider identity.
      const innerSpanA = structSpanProcessor({ ingestKey: "pk-a", endpoint: sinkA.endpoint });
      const wrappedSpanA = {
        next: innerSpanA,
        onStart: (s: Parameters<typeof innerSpanA.onStart>[0], c: Parameters<typeof innerSpanA.onStart>[1]) =>
          innerSpanA.onStart(s, c),
        onEnd: (s: Parameters<typeof innerSpanA.onEnd>[0]) => innerSpanA.onEnd(s),
        forceFlush: () => innerSpanA.forceFlush(),
        shutdown: () => innerSpanA.shutdown(),
      };
      const tpA = new NodeTracerProvider({ resource: sharedHostResource, spanProcessors: [wrappedSpanA] });
      const lpA = new LoggerProvider({
        resource: sharedHostResource,
        processors: [
          // Explicit factory serviceName wins over init()'s serviceName; environment still inherits from init().
          structLogRecordProcessor({ ingestKey: "pk-a", endpoint: sinkA.endpoint, serviceName: "explicit-log-a" }),
        ],
      });
      const mpA = new MeterProvider({
        resource: sharedHostResource,
        readers: [structMetricReader({ ingestKey: "pk-a", endpoint: sinkA.endpoint })],
      });

      const tpB = new NodeTracerProvider({
        resource: sharedHostResource,
        spanProcessors: [structSpanProcessor({ ingestKey: "pk-b", endpoint: sinkB.endpoint })],
      });
      const lpB = new LoggerProvider({
        resource: sharedHostResource,
        processors: [structLogRecordProcessor({ ingestKey: "pk-b", endpoint: sinkB.endpoint })],
      });
      const mpB = new MeterProvider({
        resource: sharedHostResource,
        readers: [structMetricReader({ ingestKey: "pk-b", endpoint: sinkB.endpoint })],
      });

      const sdkA = new StructSDK();
      const sdkB = new StructSDK();
      const initA = () =>
        sdkA.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA,
          loggerProvider: lpA,
          meterProvider: mpA,
        });
      const initB = () =>
        sdkB.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          serviceName: "billing-api",
          environment: "staging",
          observations: false,
          instrumentations: false,
          tracerProvider: tpB,
          loggerProvider: lpB,
          meterProvider: mpB,
        });

      // An unrelated provider created after both SDKs initialize must never inherit either SDK's identity.
      if (order === "A-then-B") {
        initA();
        initB();
      } else {
        initB();
        initA();
      }
      const tpUnrelated = new NodeTracerProvider({
        resource: sharedHostResource,
        spanProcessors: [structSpanProcessor({ ingestKey: "pk-u", endpoint: sinkUnrelated.endpoint })],
      });

      try {
        tpA.getTracer("a").startSpan("span-a").end();
        lpA.getLogger("a").emit({ body: "log-a" });
        mpA.getMeter("a").createCounter("metric.a").add(1);

        tpB.getTracer("b").startSpan("span-b").end();
        lpB.getLogger("b").emit({ body: "log-b" });
        mpB.getMeter("b").createCounter("metric.b").add(1);

        tpUnrelated.getTracer("u").startSpan("span-u").end();

        // Buffered exports flushed AFTER SDK shutdown still keep their bound provider identity.
        await Promise.all([sdkA.shutdown(5_000), sdkB.shutdown(5_000)]);
        await Promise.all([
          tpA.forceFlush(),
          lpA.forceFlush(),
          mpA.forceFlush(),
          tpB.forceFlush(),
          lpB.forceFlush(),
          mpB.forceFlush(),
          tpUnrelated.forceFlush(),
        ]);

        const tracesA = sinkA.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
        const logsA = sinkA.to("/v1/logs").flatMap((r) => decodeLogs(r.body));
        const metricsA = sinkA.to("/v1/metrics").flatMap((r) => decodeMetrics(r.body));
        expect(tracesA[0]!.resource["service.name"]).toBe("checkout-api");
        expect(tracesA[0]!.resource["deployment.environment.name"]).toBe("production");
        expect(logsA[0]!.resource["service.name"]).toBe("explicit-log-a");
        expect(logsA[0]!.resource["deployment.environment.name"]).toBe("production");
        expect(metricsA[0]!.resource["service.name"]).toBe("checkout-api");
        expect(metricsA[0]!.resource["deployment.environment.name"]).toBe("production");

        const tracesB = sinkB.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
        const logsB = sinkB.to("/v1/logs").flatMap((r) => decodeLogs(r.body));
        const metricsB = sinkB.to("/v1/metrics").flatMap((r) => decodeMetrics(r.body));
        expect(tracesB[0]!.resource["service.name"]).toBe("billing-api");
        expect(tracesB[0]!.resource["deployment.environment.name"]).toBe("staging");
        expect(logsB[0]!.resource["service.name"]).toBe("billing-api");
        expect(logsB[0]!.resource["deployment.environment.name"]).toBe("staging");
        expect(metricsB[0]!.resource["service.name"]).toBe("billing-api");
        expect(metricsB[0]!.resource["deployment.environment.name"]).toBe("staging");

        const tracesU = sinkUnrelated.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
        expect(tracesU[0]!.resource["service.name"]).toBe("shared-host");
        expect(tracesU[0]!.resource["deployment.environment.name"]).toBe("host-env");
        expect(tracesU[0]!.resource["deployment.environment"]).toBeUndefined();
      } finally {
        await Promise.all([
          tpA.shutdown(),
          lpA.shutdown(),
          mpA.shutdown(),
          tpB.shutdown(),
          lpB.shutdown(),
          mpB.shutdown(),
          tpUnrelated.shutdown(),
          sinkA.close(),
          sinkB.close(),
          sinkUnrelated.close(),
        ]);
      }
    }
  );

  it.each(["A-then-B", "B-then-A"] as const)(
    "preserves per-provider export identity when one span/log processor is shared across two providers (%s)",
    async (order) => {
      const sharedSink = await OtlpSink.start();
      const sharedSpanProcessor = structSpanProcessor({ ingestKey: "pk-shared", endpoint: sharedSink.endpoint });
      const sharedLogProcessor = structLogRecordProcessor({ ingestKey: "pk-shared", endpoint: sharedSink.endpoint });

      const resourceA = resourceFromAttributes({ "service.name": "host-a" });
      const resourceB = resourceFromAttributes({ "service.name": "host-b" });
      const tpA = new NodeTracerProvider({ resource: resourceA, spanProcessors: [sharedSpanProcessor] });
      const lpA = new LoggerProvider({ resource: resourceA, processors: [sharedLogProcessor] });
      const tpB = new NodeTracerProvider({ resource: resourceB, spanProcessors: [sharedSpanProcessor] });
      const lpB = new LoggerProvider({ resource: resourceB, processors: [sharedLogProcessor] });

      const sdkA = new StructSDK();
      const sdkB = new StructSDK();
      const initA = () =>
        sdkA.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA,
          loggerProvider: lpA,
        });
      const initB = () =>
        sdkB.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          serviceName: "billing-api",
          environment: "staging",
          observations: false,
          instrumentations: false,
          tracerProvider: tpB,
          loggerProvider: lpB,
        });

      try {
        if (order === "A-then-B") {
          initA();
          // Emit before B initializes (stays buffered in the shared batch processor).
          tpA.getTracer("a").startSpan("span-a-before-b").end();
          lpA.getLogger("a").emit({ body: "log-a-before-b" });
          initB();
        } else {
          initB();
          tpB.getTracer("b").startSpan("span-b-before-a").end();
          lpB.getLogger("b").emit({ body: "log-b-before-a" });
          initA();
        }

        // Emit after both SDKs are initialized.
        tpA.getTracer("a").startSpan("span-a-after").end();
        lpA.getLogger("a").emit({ body: "log-a-after" });
        tpB.getTracer("b").startSpan("span-b-after").end();
        lpB.getLogger("b").emit({ body: "log-b-after" });

        // Shut down both SDKs first, then flush providers.
        await Promise.all([sdkA.shutdown(5_000), sdkB.shutdown(5_000)]);
        await Promise.all([tpA.forceFlush(), lpA.forceFlush(), tpB.forceFlush(), lpB.forceFlush()]);

        const spans = sharedSink
          .to("/v1/traces")
          .flatMap((r) => decodeTraces(r.body).flatMap((b) => b.items.map((s) => ({ name: s.name, resource: b.resource }))));
        const logs = sharedSink
          .to("/v1/logs")
          .flatMap((r) => decodeLogs(r.body).flatMap((b) => b.items.map((l) => ({ body: l.body, resource: b.resource }))));

        expect(spans.map((s) => s.name).sort()).toEqual(
          ["span-a-after", "span-b-after", order === "A-then-B" ? "span-a-before-b" : "span-b-before-a"].sort()
        );
        expect(logs.map((l) => l.body).sort()).toEqual(
          ["log-a-after", "log-b-after", order === "A-then-B" ? "log-a-before-b" : "log-b-before-a"].sort()
        );

        for (const s of spans.filter((x) => x.name.startsWith("span-a"))) {
          expect(s.resource["service.name"]).toBe("checkout-api");
          expect(s.resource["deployment.environment.name"]).toBe("production");
        }
        for (const s of spans.filter((x) => x.name.startsWith("span-b"))) {
          expect(s.resource["service.name"]).toBe("billing-api");
          expect(s.resource["deployment.environment.name"]).toBe("staging");
        }
        for (const l of logs.filter((x) => String(x.body).startsWith("log-a"))) {
          expect(l.resource["service.name"]).toBe("checkout-api");
          expect(l.resource["deployment.environment.name"]).toBe("production");
        }
        for (const l of logs.filter((x) => String(x.body).startsWith("log-b"))) {
          expect(l.resource["service.name"]).toBe("billing-api");
          expect(l.resource["deployment.environment.name"]).toBe("staging");
        }
      } finally {
        await Promise.all([tpA.shutdown(), lpA.shutdown(), tpB.shutdown(), lpB.shutdown(), sharedSink.close()]);
      }
    }
  );

  it.each(["A-then-B", "B-then-A"] as const)(
    "warns and refuses cross-attribution when one processor AND the same Resource are shared with conflicting identities (%s)",
    async (order) => {
      const conflictSink = await OtlpSink.start();
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
      const sharedSpanProcessor = structSpanProcessor({ ingestKey: "pk-shared", endpoint: conflictSink.endpoint });
      const sharedLogProcessor = structLogRecordProcessor({ ingestKey: "pk-shared", endpoint: conflictSink.endpoint });
      const sharedResource = resourceFromAttributes({ "service.name": "shared-host" });

      const tpA = new NodeTracerProvider({ resource: sharedResource, spanProcessors: [sharedSpanProcessor] });
      const lpA = new LoggerProvider({ resource: sharedResource, processors: [sharedLogProcessor] });
      const tpB = new NodeTracerProvider({ resource: sharedResource, spanProcessors: [sharedSpanProcessor] });
      const lpB = new LoggerProvider({ resource: sharedResource, processors: [sharedLogProcessor] });

      const sdkA = new StructSDK();
      const sdkB = new StructSDK();
      const initA = () =>
        sdkA.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA,
          loggerProvider: lpA,
        });
      const initB = () =>
        sdkB.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          serviceName: "billing-api",
          environment: "staging",
          observations: false,
          instrumentations: false,
          tracerProvider: tpB,
          loggerProvider: lpB,
        });

      try {
        if (order === "A-then-B") {
          initA();
          tpA.getTracer("a").startSpan("span-a-before-b").end();
          lpA.getLogger("a").emit({ body: "log-a-before-b" });
          initB();
        } else {
          initB();
          tpB.getTracer("b").startSpan("span-b-before-a").end();
          lpB.getLogger("b").emit({ body: "log-b-before-a" });
          initA();
        }
        tpA.getTracer("a").startSpan("span-a-after").end();
        lpA.getLogger("a").emit({ body: "log-a-after" });
        tpB.getTracer("b").startSpan("span-b-after").end();
        lpB.getLogger("b").emit({ body: "log-b-after" });

        await Promise.all([sdkA.shutdown(5_000), sdkB.shutdown(5_000)]);
        await Promise.all([tpA.forceFlush(), lpA.forceFlush(), tpB.forceFlush(), lpB.forceFlush()]);

        expect(
          warnSpy.mock.calls.some((c) => String(c[0]).includes("conflicting serviceName/serviceVersion/environment overrides"))
        ).toBe(true);

        const spans = conflictSink
          .to("/v1/traces")
          .flatMap((r) => decodeTraces(r.body).flatMap((b) => b.items.map((s) => ({ name: s.name, resource: b.resource }))));
        const logs = conflictSink
          .to("/v1/logs")
          .flatMap((r) => decodeLogs(r.body).flatMap((b) => b.items.map((l) => ({ body: l.body, resource: b.resource }))));

        expect(spans.map((s) => s.name).sort()).toEqual(
          ["span-a-after", "span-b-after", order === "A-then-B" ? "span-a-before-b" : "span-b-before-a"].sort()
        );
        expect(logs.map((l) => l.body).sort()).toEqual(
          ["log-a-after", "log-b-after", order === "A-then-B" ? "log-a-before-b" : "log-b-before-a"].sort()
        );
        // Neither provider acquires the other's identity; both fall back cleanly to the untouched host resource.
        for (const item of [...spans, ...logs]) {
          expect(item.resource["service.name"]).toBe("shared-host");
          expect(item.resource["deployment.environment"]).toBeUndefined();
        }
      } finally {
        warnSpy.mockRestore();
        await Promise.all([tpA.shutdown(), lpA.shutdown(), tpB.shutdown(), lpB.shutdown(), conflictSink.close()]);
      }
    }
  );

  it("warns on hidden (#next) wrappers and opaque adapters, never leaks across shared resources to unrelated providers, and honors explicit factory identity on both direct and hidden siblings", async () => {
    const [directSink, hiddenSink, adapterSink, unrelatedSink, vendorSink] = await Promise.all([
      OtlpSink.start(),
      OtlpSink.start(),
      OtlpSink.start(),
      OtlpSink.start(),
      OtlpSink.start(),
    ]);
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);

    class PrivateFieldSpanWrapper {
      #next: ReturnType<typeof structSpanProcessor>;
      constructor(next: ReturnType<typeof structSpanProcessor>) {
        this.#next = next;
      }
      onStart(span: Parameters<ReturnType<typeof structSpanProcessor>["onStart"]>[0], ctx: Parameters<ReturnType<typeof structSpanProcessor>["onStart"]>[1]): void {
        this.#next.onStart(span, ctx);
      }
      onEnd(span: Parameters<ReturnType<typeof structSpanProcessor>["onEnd"]>[0]): void {
        this.#next.onEnd(span);
      }
      forceFlush(): Promise<void> {
        return this.#next.forceFlush();
      }
      shutdown(): Promise<void> {
        return this.#next.shutdown();
      }
    }

    const sharedRes = resourceFromAttributes({ "service.name": "host-shared" });

    // Provider A has ONLY a #next-wrapped processor (no discoverable slot) -> init() warns, and must NOT
    // leak identity via sharedRes to unrelated providers sharing sharedRes.
    const tpHiddenOnly = new NodeTracerProvider({
      resource: sharedRes,
      spanProcessors: [
        new PrivateFieldSpanWrapper(
          structSpanProcessor({
            ingestKey: "pk-pf",
            endpoint: hiddenSink.endpoint,
            serviceName: "hidden-explicit-svc",
            environment: "staging",
          })
        ),
      ],
    });
    // Provider D has BOTH a direct Struct processor and a #next-wrapped Struct processor (with explicit identity)
    // plus a vendor sibling.
    const tpDirectAndHidden = new NodeTracerProvider({
      resource: resourceFromAttributes({ "service.name": "host-mixed" }),
      spanProcessors: [
        new BatchSpanProcessor(new OTLPTraceExporter({ url: `${vendorSink.endpoint}/v1/traces` })),
        structSpanProcessor({ ingestKey: "pk-dir", endpoint: directSink.endpoint }),
        new PrivateFieldSpanWrapper(
          structSpanProcessor({
            ingestKey: "pk-hid",
            endpoint: hiddenSink.endpoint,
            serviceName: "mixed-svc",
            environment: "production",
          })
        ),
      ],
    });
    // Unrelated providers C (traces, logs, metrics) share sharedRes with tpHiddenOnly and must stay untouched.
    const tpUnrelated = new NodeTracerProvider({
      resource: sharedRes,
      spanProcessors: [structSpanProcessor({ ingestKey: "pk-u", endpoint: unrelatedSink.endpoint })],
    });
    const lpUnrelated = new LoggerProvider({
      resource: sharedRes,
      processors: [structLogRecordProcessor({ ingestKey: "pk-u", endpoint: unrelatedSink.endpoint })],
    });
    const mpUnrelated = new MeterProvider({
      resource: sharedRes,
      readers: [structMetricReader({ ingestKey: "pk-u", endpoint: unrelatedSink.endpoint })],
    });

    // Opaque public-interface TracerProvider adapter with explicit factory identity.
    const realAdapterProvider = new NodeTracerProvider({
      resource: resourceFromAttributes({ "service.name": "host-adapter" }),
      spanProcessors: [
        structSpanProcessor({
          ingestKey: "pk-ad",
          endpoint: adapterSink.endpoint,
          serviceName: "adapter-explicit-svc",
          environment: "production",
        }),
      ],
    });
    const opaqueAdapter = {
      getTracer: (name: string, version?: string, options?: Parameters<NodeTracerProvider["getTracer"]>[2]) =>
        realAdapterProvider.getTracer(name, version, options),
    };

    const sdkHidden = new StructSDK();
    const sdkMixed = new StructSDK();
    const sdkAdapter = new StructSDK();

    try {
      sdkHidden.init({
        ingestKey: "pk-pf",
        endpoint: structIngest.endpoint,
        serviceName: "should-not-leak-to-unrelated",
        environment: "canary",
        observations: false,
        instrumentations: false,
        tracerProvider: tpHiddenOnly,
      });
      await sdkHidden.agent({ name: "hidden-agent" }, () => 1);

      sdkMixed.init({
        ingestKey: "pk-dir",
        endpoint: structIngest.endpoint,
        serviceName: "mixed-svc",
        environment: "production",
        observations: false,
        instrumentations: false,
        tracerProvider: tpDirectAndHidden,
      });
      await sdkMixed.agent({ name: "mixed-agent" }, () => 2);

      sdkAdapter.init({
        ingestKey: "pk-ad",
        endpoint: structIngest.endpoint,
        serviceName: "ignored-by-opaque-adapter",
        environment: "dev",
        observations: false,
        instrumentations: false,
        tracerProvider: opaqueAdapter,
      });
      await sdkAdapter.agent({ name: "adapter-agent" }, () => 3);

      tpUnrelated.getTracer("u").startSpan("u-span").end();
      lpUnrelated.getLogger("u").emit({ body: "u-log" });
      mpUnrelated.getMeter("u").createCounter("u.counter").add(1);

      await Promise.all([sdkHidden.shutdown(5_000), sdkMixed.shutdown(5_000), sdkAdapter.shutdown(5_000)]);
      await Promise.all([
        tpHiddenOnly.forceFlush(),
        tpDirectAndHidden.forceFlush(),
        realAdapterProvider.forceFlush(),
        tpUnrelated.forceFlush(),
        lpUnrelated.forceFlush(),
        mpUnrelated.forceFlush(),
      ]);

      // Both hidden-only provider and opaque adapter logged actionable warnings.
      const unboundWarnings = warnSpy.mock.calls.filter((c) =>
        String(c[0]).includes("could not associate serviceName/serviceVersion/environment")
      );
      expect(unboundWarnings).toHaveLength(2);

      // Direct + hidden siblings on tpDirectAndHidden both exported mixed-svc/production; vendor kept host-mixed.
      const dirBatches = directSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(dirBatches[0]!.resource["service.name"]).toBe("mixed-svc");
      expect(dirBatches[0]!.resource["deployment.environment.name"]).toBe("production");
      const hidBatches = hiddenSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      const mixedHid = hidBatches.find((b) => b.items.some((s) => s.name === "invoke_agent mixed-agent"))!;
      const hiddenOnlyHid = hidBatches.find((b) => b.items.some((s) => s.name === "invoke_agent hidden-agent"))!;
      expect(mixedHid.resource["service.name"]).toBe("mixed-svc");
      expect(mixedHid.resource["deployment.environment.name"]).toBe("production");
      expect(hiddenOnlyHid.resource["service.name"]).toBe("hidden-explicit-svc");
      expect(hiddenOnlyHid.resource["deployment.environment.name"]).toBe("staging");
      const vendorBatches = vendorSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(vendorBatches[0]!.resource["service.name"]).toBe("host-mixed");
      expect(vendorBatches[0]!.resource["deployment.environment"]).toBeUndefined();

      // Unrelated traces, logs, and metrics sharing sharedRes with tpHiddenOnly all arrived and kept host-shared untouched.
      expect(unrelatedSink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body))).map((s) => s.name)).toEqual(["u-span"]);
      expect(unrelatedSink.to("/v1/logs").flatMap((r) => itemsOf(decodeLogs(r.body))).map((l) => l.body)).toEqual(["u-log"]);
      expect(unrelatedSink.to("/v1/metrics").flatMap((r) => itemsOf(decodeMetrics(r.body))).map((m) => m.name)).toEqual(["u.counter"]);
      for (const batch of [
        ...unrelatedSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body)),
        ...unrelatedSink.to("/v1/logs").flatMap((r) => decodeLogs(r.body)),
        ...unrelatedSink.to("/v1/metrics").flatMap((r) => decodeMetrics(r.body)),
      ]) {
        expect(batch.resource["service.name"]).toBe("host-shared");
        expect(batch.resource["deployment.environment"]).toBeUndefined();
      }

      // Opaque adapter with explicit factory identity exported adapter-explicit-svc/production.
      const adapterBatches = adapterSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(adapterBatches[0]!.resource["service.name"]).toBe("adapter-explicit-svc");
      expect(adapterBatches[0]!.resource["deployment.environment.name"]).toBe("production");
    } finally {
      warnSpy.mockRestore();
      await Promise.all([
        tpHiddenOnly.shutdown(),
        tpDirectAndHidden.shutdown(),
        realAdapterProvider.shutdown(),
        tpUnrelated.shutdown(),
        lpUnrelated.shutdown(),
        mpUnrelated.shutdown(),
        directSink.close(),
        hiddenSink.close(),
        adapterSink.close(),
        unrelatedSink.close(),
        vendorSink.close(),
      ]);
    }
  });

  it.each(["A-then-B", "B-then-A"] as const)(
    "applies explicit factory overrides before conflict detection on a shared processor/resource (%s)",
    async (order) => {
      const agreedSink = await OtlpSink.start();
      const conflictSink = await OtlpSink.start();
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);

      // Case 1: factory overrides serviceName="common"; SDKs disagree only on serviceName and agree on environment="production" -> no conflict.
      const sharedAgreed = structSpanProcessor({
        ingestKey: "pk-agreed",
        endpoint: agreedSink.endpoint,
        serviceName: "common",
      });
      const resAgreed = resourceFromAttributes({ "service.name": "shared-host" });
      const tpA1 = new NodeTracerProvider({ resource: resAgreed, spanProcessors: [sharedAgreed] });
      const tpB1 = new NodeTracerProvider({ resource: resAgreed, spanProcessors: [sharedAgreed] });
      const sdkA1 = new StructSDK();
      const sdkB1 = new StructSDK();

      // Case 2: factory overrides serviceName="common"; SDKs disagree on non-overridden environment -> conflict still detected.
      const sharedConflict = structSpanProcessor({
        ingestKey: "pk-conflict",
        endpoint: conflictSink.endpoint,
        serviceName: "common",
      });
      const resConflict = resourceFromAttributes({ "service.name": "shared-host" });
      const tpA2 = new NodeTracerProvider({ resource: resConflict, spanProcessors: [sharedConflict] });
      const tpB2 = new NodeTracerProvider({ resource: resConflict, spanProcessors: [sharedConflict] });
      const sdkA2 = new StructSDK();
      const sdkB2 = new StructSDK();

      const run1A = () =>
        sdkA1.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA1,
        });
      const run1B = () =>
        sdkB1.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          serviceName: "billing-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpB1,
        });
      const run2A = () =>
        sdkA2.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          environment: "production",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA2,
        });
      const run2B = () =>
        sdkB2.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          serviceName: "billing-api",
          environment: "staging",
          observations: false,
          instrumentations: false,
          tracerProvider: tpB2,
        });

      try {
        if (order === "A-then-B") {
          run1A();
          run1B();
        } else {
          run1B();
          run1A();
        }
        expect(
          warnSpy.mock.calls.some((c) => String(c[0]).includes("conflicting serviceName/serviceVersion/environment overrides"))
        ).toBe(false);

        tpA1.getTracer("a").startSpan("agreed-a").end();
        tpB1.getTracer("b").startSpan("agreed-b").end();
        await Promise.all([sdkA1.shutdown(5_000), sdkB1.shutdown(5_000)]);
        await Promise.all([tpA1.forceFlush(), tpB1.forceFlush()]);

        const agreedSpans = agreedSink
          .to("/v1/traces")
          .flatMap((r) => decodeTraces(r.body).flatMap((b) => b.items.map((s) => ({ name: s.name, resource: b.resource }))));
        expect(agreedSpans.map((s) => s.name).sort()).toEqual(["agreed-a", "agreed-b"]);
        for (const s of agreedSpans) {
          expect(s.resource["service.name"]).toBe("common");
          expect(s.resource["deployment.environment.name"]).toBe("production");
        }

        // Now exercise conflicting non-overridden field (environment: production vs staging).
        if (order === "A-then-B") {
          run2A();
          run2B();
        } else {
          run2B();
          run2A();
        }
        expect(
          warnSpy.mock.calls.some((c) => String(c[0]).includes("conflicting serviceName/serviceVersion/environment overrides"))
        ).toBe(true);
        tpA2.getTracer("a").startSpan("conflict-a").end();
        tpB2.getTracer("b").startSpan("conflict-b").end();
        await Promise.all([sdkA2.shutdown(5_000), sdkB2.shutdown(5_000)]);
        await Promise.all([tpA2.forceFlush(), tpB2.forceFlush()]);

        const conflictSpans = conflictSink
          .to("/v1/traces")
          .flatMap((r) => decodeTraces(r.body).flatMap((b) => b.items.map((s) => ({ name: s.name, resource: b.resource }))));
        expect(conflictSpans.map((s) => s.name).sort()).toEqual(["conflict-a", "conflict-b"]);
        for (const s of conflictSpans) {
          expect(s.resource["service.name"]).toBe("common");
          expect(s.resource["deployment.environment"]).toBeUndefined();
        }
      } finally {
        warnSpy.mockRestore();
        await Promise.all([
          tpA1.shutdown(),
          tpB1.shutdown(),
          tpA2.shutdown(),
          tpB2.shutdown(),
          agreedSink.close(),
          conflictSink.close(),
        ]);
      }
    }
  );

  it("treats a getTracer adapter that exposes processors but hides its Resource as unbound and warns clearly", async () => {
    const plainSink = await OtlpSink.start();
    const explicitSink = await OtlpSink.start();
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);

    const plainProc = structSpanProcessor({ ingestKey: "pk-p", endpoint: plainSink.endpoint });
    const realPlain = new NodeTracerProvider({
      resource: resourceFromAttributes({ "service.name": "host-res-hidden" }),
      spanProcessors: [plainProc],
    });
    const adapterPlain = {
      processors: [plainProc],
      getTracer: (name: string, version?: string, options?: Parameters<NodeTracerProvider["getTracer"]>[2]) =>
        realPlain.getTracer(name, version, options),
    };

    const explicitProc = structSpanProcessor({
      ingestKey: "pk-e",
      endpoint: explicitSink.endpoint,
      serviceName: "explicit-adapter-svc",
      environment: "production",
    });
    const realExplicit = new NodeTracerProvider({
      resource: resourceFromAttributes({ "service.name": "host-res-hidden-2" }),
      spanProcessors: [explicitProc],
    });
    const adapterExplicit = {
      processors: [explicitProc],
      getTracer: (name: string, version?: string, options?: Parameters<NodeTracerProvider["getTracer"]>[2]) =>
        realExplicit.getTracer(name, version, options),
    };

    const sdkPlain = new StructSDK();
    const sdkExplicit = new StructSDK();
    try {
      sdkPlain.init({
        ingestKey: "pk-p",
        endpoint: structIngest.endpoint,
        serviceName: "from-init-plain",
        environment: "staging",
        observations: false,
        instrumentations: false,
        tracerProvider: adapterPlain,
      });
      await sdkPlain.agent({ name: "plain-adapter" }, () => 1);

      sdkExplicit.init({
        ingestKey: "pk-e",
        endpoint: structIngest.endpoint,
        serviceName: "from-init-ignored",
        environment: "dev",
        observations: false,
        instrumentations: false,
        tracerProvider: adapterExplicit,
      });
      await sdkExplicit.agent({ name: "explicit-adapter" }, () => 2);

      await Promise.all([sdkPlain.shutdown(5_000), sdkExplicit.shutdown(5_000)]);
      await Promise.all([realPlain.forceFlush(), realExplicit.forceFlush()]);

      const unboundWarnings = warnSpy.mock.calls.filter((c) =>
        String(c[0]).includes("could not associate serviceName/serviceVersion/environment")
      );
      expect(unboundWarnings).toHaveLength(2);

      const plainBatches = plainSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(plainBatches[0]!.resource["service.name"]).toBe("host-res-hidden");
      expect(plainBatches[0]!.resource["deployment.environment"]).toBeUndefined();

      const explicitBatches = explicitSink.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      expect(explicitBatches[0]!.resource["service.name"]).toBe("explicit-adapter-svc");
      expect(explicitBatches[0]!.resource["deployment.environment.name"]).toBe("production");
    } finally {
      warnSpy.mockRestore();
      await Promise.all([realPlain.shutdown(), realExplicit.shutdown(), plainSink.close(), explicitSink.close()]);
    }
  });

  it.each(["A-then-B", "B-then-A"] as const)(
    "warns and keeps host identity when a shared processor/resource is initialized by one SDK with overrides and another with no overrides (%s)",
    async (order) => {
      const sink = await OtlpSink.start();
      const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
      const sharedSpan = structSpanProcessor({ ingestKey: "pk-shared", endpoint: sink.endpoint });
      const sharedLog = structLogRecordProcessor({ ingestKey: "pk-shared", endpoint: sink.endpoint });
      const sharedRes = resourceFromAttributes({ "service.name": "shared-host" });

      const tpA = new NodeTracerProvider({ resource: sharedRes, spanProcessors: [sharedSpan] });
      const lpA = new LoggerProvider({ resource: sharedRes, processors: [sharedLog] });
      const tpB = new NodeTracerProvider({ resource: sharedRes, spanProcessors: [sharedSpan] });
      const lpB = new LoggerProvider({ resource: sharedRes, processors: [sharedLog] });

      const sdkA = new StructSDK();
      const sdkB = new StructSDK();
      const runA = () =>
        sdkA.init({
          ingestKey: "pk-a",
          endpoint: structIngest.endpoint,
          serviceName: "checkout-api",
          observations: false,
          instrumentations: false,
          tracerProvider: tpA,
          loggerProvider: lpA,
        });
      const runB = () =>
        sdkB.init({
          ingestKey: "pk-b",
          endpoint: structIngest.endpoint,
          observations: false,
          instrumentations: false,
          tracerProvider: tpB,
          loggerProvider: lpB,
        });

      try {
        if (order === "A-then-B") {
          runA();
          tpA.getTracer("a").startSpan("a-before-b").end();
          lpA.getLogger("a").emit({ body: "log-a-before-b" });
          runB();
        } else {
          runB();
          tpB.getTracer("b").startSpan("b-before-a").end();
          lpB.getLogger("b").emit({ body: "log-b-before-a" });
          runA();
        }
        tpA.getTracer("a").startSpan("a-after").end();
        lpA.getLogger("a").emit({ body: "log-a-after" });
        tpB.getTracer("b").startSpan("b-after").end();
        lpB.getLogger("b").emit({ body: "log-b-after" });

        await Promise.all([sdkA.shutdown(5_000), sdkB.shutdown(5_000)]);
        await Promise.all([tpA.forceFlush(), lpA.forceFlush(), tpB.forceFlush(), lpB.forceFlush()]);

        expect(
          warnSpy.mock.calls.some((c) => String(c[0]).includes("conflicting serviceName/serviceVersion/environment overrides"))
        ).toBe(true);

        const spans = sink
          .to("/v1/traces")
          .flatMap((r) => decodeTraces(r.body).flatMap((b) => b.items.map((s) => ({ name: s.name, resource: b.resource }))));
        const logs = sink
          .to("/v1/logs")
          .flatMap((r) => decodeLogs(r.body).flatMap((b) => b.items.map((l) => ({ body: l.body, resource: b.resource }))));

        expect(spans.map((s) => s.name).sort()).toEqual(
          ["a-after", "b-after", order === "A-then-B" ? "a-before-b" : "b-before-a"].sort()
        );
        expect(logs.map((l) => l.body).sort()).toEqual(
          ["log-a-after", "log-b-after", order === "A-then-B" ? "log-a-before-b" : "log-b-before-a"].sort()
        );
        for (const item of [...spans, ...logs]) {
          expect(item.resource["service.name"]).toBe("shared-host");
        }
      } finally {
        warnSpy.mockRestore();
        await Promise.all([tpA.shutdown(), lpA.shutdown(), tpB.shutdown(), lpB.shutdown(), sink.close()]);
      }
    }
  );
});
