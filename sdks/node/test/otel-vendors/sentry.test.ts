/**
 * Struct's span processor in Sentry's custom OpenTelemetry setup (`@sentry/node` 10, the last
 * Sentry line built on OpenTelemetry's SDK): `skipOpenTelemetrySetup`, then the app's own
 * `NodeTracerProvider` with Sentry's sampler, processor, propagator and context manager.
 * Sentry 11 dropped OpenTelemetry's SDK, so it has no processor list to add Struct's to.
 * Sentry lives in `test/fixtures/otel-vendors` (installed by `install:vendors`; opt-in suite `test:vendors`); its DSN points
 * at a local receiver, so nothing leaves the machine.
 */
import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { structSpanProcessor } from "../../src/index.js";
import { expectSameSpans, fixtureRequire, fixtureVersion, structSpans } from "../helpers/otel-host.js";
import { OtlpSink } from "../helpers/otlp-sink.js";

let struct: OtlpSink;
let sentry: OtlpSink;

beforeAll(async () => {
  struct = await OtlpSink.start();
  sentry = await OtlpSink.start();
});

afterAll(async () => {
  await struct.close();
  await sentry.close();
});

describe("Struct's span processor in Sentry's custom OpenTelemetry setup", () => {
  it("exports the app's spans to Struct while Sentry still sends its transaction", async () => {
    const vendors = fixtureRequire("otel-vendors");
    expect(fixtureVersion("otel-vendors", "@sentry/node")).toMatch(/^10\./);
    const Sentry = vendors("@sentry/node");
    const { SentryPropagator, SentrySampler, SentrySpanProcessor } = vendors("@sentry/opentelemetry");
    const { InMemorySpanExporter, SimpleSpanProcessor } = vendors("@opentelemetry/sdk-trace-base");
    const { NodeTracerProvider } = vendors("@opentelemetry/sdk-trace-node");

    const port = new URL(sentry.endpoint).port;
    const client = Sentry.init({
      dsn: `http://public@127.0.0.1:${port}/1`,
      skipOpenTelemetrySetup: true,
      tracesSampleRate: 1,
      defaultIntegrations: false,
    });
    const hostSpans = new InMemorySpanExporter();
    const provider = new NodeTracerProvider({
      sampler: new SentrySampler(client),
      spanProcessors: [
        new SentrySpanProcessor(),
        new SimpleSpanProcessor(hostSpans),
        structSpanProcessor({ ingestKey: "pk-test", endpoint: struct.endpoint }),
      ],
    });
    provider.register({ propagator: new SentryPropagator(), contextManager: new Sentry.SentryContextManager() });
    Sentry.validateOpenTelemetrySetup();

    Sentry.startSpan({ name: "GET /orders", op: "http.server", attributes: { "http.request.method": "GET" } }, () => {
      Sentry.startSpan({ name: "SELECT orders", op: "db", attributes: { "db.system.name": "postgresql" } }, () => undefined);
    });
    const hostFinishedSpans = hostSpans.getFinishedSpans();
    await Sentry.flush(5_000);
    await provider.forceFlush();
    await struct.waitFor("/v1/traces");

    expectSameSpans(hostFinishedSpans, structSpans(struct), {
      "GET /orders": { "http.request.method": "GET", "sentry.op": "http.server" },
      "SELECT orders": { "db.system.name": "postgresql", "sentry.op": "db" },
    });
    // Sentry's own pipeline: one transaction envelope with both spans.
    const [envelope] = await sentry.waitFor("/api/1/envelope/");
    const text = envelope!.body.toString("utf8");
    expect(text).toContain('"type":"transaction"');
    expect(text).toContain("GET /orders");
    expect(text).toContain("SELECT orders");
    await provider.shutdown();
    await Sentry.close(1_000);
    const api = vendors("@opentelemetry/api");
    api.trace.disable();
    api.context.disable();
    api.propagation.disable();
  });

  it("drops SentrySampler's sentry.url traceState on export while keeping Sentry's live context intact", async () => {
    const structOnly = await OtlpSink.start();
    const sentryOnly = await OtlpSink.start();
    const vendors = fixtureRequire("otel-vendors");
    const api = vendors("@opentelemetry/api");
    const Sentry = vendors("@sentry/node");
    const { SentryPropagator, SentrySampler, SentrySpanProcessor } = vendors("@sentry/opentelemetry");
    const { InMemorySpanExporter, SimpleSpanProcessor } = vendors("@opentelemetry/sdk-trace-base");
    const { NodeTracerProvider } = vendors("@opentelemetry/sdk-trace-node");

    const port = new URL(sentryOnly.endpoint).port;
    const client = Sentry.init({
      dsn: `http://public@127.0.0.1:${port}/1`,
      skipOpenTelemetrySetup: true,
      tracesSampleRate: 1,
      defaultIntegrations: false,
    });
    const hostSpans = new InMemorySpanExporter();
    const provider = new NodeTracerProvider({
      sampler: new SentrySampler(client),
      spanProcessors: [
        new SentrySpanProcessor(),
        new SimpleSpanProcessor(hostSpans),
        structSpanProcessor({ ingestKey: "pk-test", endpoint: structOnly.endpoint }),
      ],
    });
    provider.register({ propagator: new SentryPropagator(), contextManager: new Sentry.SentryContextManager() });

    const secretUrl = "https://api.stripe.com/v1/customers?email=LEAK_SENTRY@example.com&token=SECRET";
    try {
      // Root span sets url.full, so SentrySampler writes sentry.url=<secretUrl> into W3C traceState;
      // child span carries NO url attribute, only the inherited traceState.
      Sentry.startSpan({ name: "GET /checkout", op: "http.server", attributes: { "url.full": secretUrl } }, () => {
        Sentry.startSpan({ name: "charge.worker", op: "task" }, () => undefined);
      });
      const hostFinished = hostSpans.getFinishedSpans();
      const hostChild = hostFinished.find((s: { name: string }) => s.name === "charge.worker")!;
      // Confirm Sentry 10 really wrote sentry.url into the live traceState and we did not mutate it.
      expect(hostChild.spanContext().traceState?.serialize()).toContain("LEAK_SENTRY");

      await Sentry.flush(5_000);
      await provider.forceFlush();
      await structOnly.waitFor("/v1/traces");

      const exported = structSpans(structOnly);
      const exportedChild = exported.find((s) => s.name === "charge.worker")!;
      const exportedRoot = exported.find((s) => s.name === "GET /checkout")!;
      expect(exportedRoot.traceState).toBe("");
      expect(exportedChild.traceState).toBe("");
      expect(JSON.stringify(exportedChild)).not.toContain("LEAK_SENTRY");
      expect(JSON.stringify(exportedChild)).not.toContain("sentry.url");

      const [envelope] = await sentryOnly.waitFor("/api/1/envelope/");
      expect(envelope!.body.toString("utf8")).toContain("charge.worker");
    } finally {
      await provider.shutdown();
      await Sentry.close(1_000);
      api.trace.disable();
      api.context.disable();
      api.propagation.disable();
      await Promise.all([structOnly.close(), sentryOnly.close()]);
    }
  });
});
