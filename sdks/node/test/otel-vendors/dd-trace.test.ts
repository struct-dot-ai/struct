/**
 * Struct's span processor in `dd-trace`'s OpenTelemetry API: `new tracer.TracerProvider({
 * spanProcessors })`, then `register()`. That provider is not OpenTelemetry's SDK: it hands its
 * processors bridge spans whose data stays in the Datadog span, so Struct can export none of
 * them (a known gap). What must hold is that adding Struct changes nothing for dd-trace and
 * never throws. dd-trace lives in `test/fixtures/otel-vendors`
 * (installed by `install:vendors`, without its optional native add-ons; opt-in suite `test:vendors`) and needs Node.js 22 or
 * later, its `engines`. Its agent URL points at a local receiver, so nothing leaves the machine.
 */
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { structSpanProcessor } from "../../src/index.js";
import { fixtureRequire, fixtureVersion, nodeAtLeast, structSpans } from "../helpers/otel-host.js";
import { OtlpSink } from "../helpers/otlp-sink.js";

let struct: OtlpSink;
let agent: OtlpSink;

beforeAll(async () => {
  struct = await OtlpSink.start();
  agent = await OtlpSink.start();
});

afterAll(async () => {
  vi.unstubAllEnvs();
  await struct.close();
  await agent.close();
});

describe.skipIf(!nodeAtLeast(22))("Struct's span processor in dd-trace's OpenTelemetry API", () => {
  it("leaves dd-trace's spans and their export to the agent unchanged, and exports none of them", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    vi.stubEnv("DD_TRACE_STARTUP_LOGS", "false");
    vi.stubEnv("DD_INSTRUMENTATION_TELEMETRY_ENABLED", "false");
    vi.stubEnv("DD_REMOTE_CONFIGURATION_ENABLED", "false");
    vi.stubEnv("DD_RUNTIME_METRICS_ENABLED", "false");
    const vendors = fixtureRequire("otel-vendors");
    expect(fixtureVersion("otel-vendors", "dd-trace")).toMatch(/^6\./);
    const tracer = vendors("dd-trace").init({ url: agent.endpoint, plugins: false, flushInterval: 0 });

    const provider = new tracer.TracerProvider({
      spanProcessors: [structSpanProcessor({ ingestKey: "pk-test", endpoint: struct.endpoint })],
    });
    provider.register();
    const otel = provider.getTracer("checkout");
    otel.startActiveSpan("GET /orders", { attributes: { "http.request.method": "GET" } }, (root: { end(): void }) => {
      otel.startSpan("SELECT orders", { attributes: { "db.system.name": "postgresql" } }).end();
      root.end();
    });
    await provider.forceFlush();

    const traces = await agent.waitFor("/v0.4/traces");
    const payload = Buffer.concat(traces.map((r) => r.body)).toString("latin1");
    expect(payload).toContain("GET /orders");
    expect(payload).toContain("SELECT orders");

    // dd-trace's spans keep their data inside the Datadog span: no resource, scope or
    // attributes for OTLP to read. Struct's processor skips them, says so once, and sends nothing.
    await new Promise((resolve) => setTimeout(resolve, 1_500));
    expect(struct.requests).toEqual([]);
    expect(structSpans(struct)).toEqual([]);
    const lines = warn.mock.calls.map((c) => String(c[0]));
    expect(lines).toEqual([expect.stringContaining("structSpanProcessor() skips spans without OpenTelemetry SDK span fields")]);
  });
});
