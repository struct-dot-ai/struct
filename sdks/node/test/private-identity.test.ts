import { envDetector, resourceFromAttributes } from "@opentelemetry/resources";
import { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";
import { hostname } from "node:os";
import { afterEach, expect, it, vi } from "vitest";

import { StructSDK, structSpanProcessor, type InitOptions } from "../src/index.js";
import { Health } from "../src/observations/runtime/health.js";
import type { ObservationsRuntime } from "../src/observations/runtime/index.js";
import { OtlpSink, decodeLogs, decodeTraces, itemsOf } from "./helpers/otlp-sink.js";

afterEach(() => {
  Health.resetSharedForTests();
  vi.restoreAllMocks();
  vi.unstubAllEnvs();
});

const config = "/api/observations/runtime/config";
const labels = [
  "service.name=store",
  "service.version=2%2B3",
  "deployment.environment.name=green",
  "deployment.environment=blue",
  "service.instance.id=app-instance",
  "host.name=app-host",
  "process.pid=9876",
  "app.team=shipping",
].join(",");

async function collect(options: Partial<InitOptions> = {}) {
  const receiver = await OtlpSink.start();
  const rules = await OtlpSink.start({ then: "403" });
  const sdk = new StructSDK();
  try {
    vi.stubEnv("STRUCT_OBSERVATIONS", "on");
    sdk.init({ ingestKey: "sk-v1.synthetic.test", endpoint: receiver.endpoint, apiUrl: rules.endpoint, ...options });
    sdk.getTracer().startSpan("order").end();
    sdk.getLogger().emit({ body: "received" });
    const runtime = (sdk as unknown as { _observations?: ObservationsRuntime })._observations;
    if (runtime) {
      await runtime.ready;
      await runtime.pollNow();
      await runtime.pollNow();
    }
    await sdk.flush();
    const spans = receiver.to("/v1/traces").flatMap(({ body }) => decodeTraces(body));
    const logs = receiver.to("/v1/logs").flatMap(({ body }) => decodeLogs(body));
    expect(itemsOf(spans).map((s) => s.name)).toEqual(["order"]);
    expect(itemsOf(logs).some((r) => r.body === "received")).toBe(true);
    return { spans, logs, reads: rules.requests.map((r) => r.path) };
  } finally {
    await sdk.shutdown();
    await Promise.all([receiver.close(), rules.close()]);
  }
}

it("keeps private identity and health on the requested scope after a denial", async () => {
  vi.stubEnv("OTEL_SERVICE_NAME", "orders");
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", labels);
  const { spans, logs, reads } = await collect();
  expect(reads.length).toBeGreaterThanOrEqual(2);
  expect(new Set(reads)).toEqual(new Set([`${config}?service=orders&environment=green`]));
  expect(itemsOf(logs).some((r) => r.eventName === "struct.observations.health")).toBe(true);
  for (const { resource } of [...spans, ...logs]) {
    expect(resource).toMatchObject({
      "service.name": "orders",
      "service.version": "2+3",
      "deployment.environment.name": "green",
      "deployment.environment": "blue",
      "host.name": hostname(),
    });
    for (const key of ["service.instance.id", "process.pid", "app.team"]) expect(resource[key]).toBeUndefined();
  }
});

it.each([
  { attributes: undefined, options: {}, name: "default-agent", version: "0.0.0", env: "development" },
  { attributes: "service.name=store,deployment.environment=blue", options: {}, name: "store", version: "0.0.0", env: "blue" },
  {
    attributes: "service.name=store,deployment.environment.name=,deployment.environment=blue",
    options: { serviceName: "cart" }, name: "cart", version: "0.0.0", env: "blue",
  },
  {
    attributes: "service.version=2,deployment.environment.name=green",
    options: { serviceVersion: "1" }, name: "default-agent", version: "1", env: "green",
  },
  { attributes: labels, options: { environment: "dev" }, name: "store", version: "2+3", env: "dev" },
])("fills missing fields independently for $name / $env", async ({ attributes, options, name, version, env }) => {
  vi.stubEnv("OTEL_SERVICE_NAME", undefined);
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", attributes);
  const { spans, reads } = await collect(options);
  expect(spans[0]!.resource).toMatchObject({
    "service.name": name,
    "service.version": version,
    "deployment.environment.name": env,
    "deployment.environment": env,
  });
  expect(new Set(reads)).toEqual(new Set([`${config}?service=${name}&environment=${env}`]));
});

it.each([{ serviceName: "" }, { environment: "" }, { observations: false }])(
  "does not enable polling from the environment with %j",
  async (options) => {
    vi.stubEnv("OTEL_SERVICE_NAME", "orders");
    vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", labels);
    const { reads } = await collect(options);
    expect(reads).toEqual([]);
  }
);

it("keeps explicit identity and defaults when the detector fails", async () => {
  vi.spyOn(envDetector, "detect").mockImplementation(() => {
    throw new Error("unavailable");
  });
  const { spans } = await collect({ serviceName: "cart", observations: false });
  expect(spans[0]!.resource).toMatchObject({
    "service.name": "cart",
    "service.version": "0.0.0",
    "deployment.environment.name": "development",
  });
});

it("does not bind inferred identity to a factory on the application provider", async () => {
  vi.stubEnv("OTEL_SERVICE_NAME", "orders");
  vi.stubEnv("OTEL_RESOURCE_ATTRIBUTES", labels);
  const sink = await OtlpSink.start();
  const target = { endpoint: sink.endpoint, ingestKey: "pk-test" };
  const app = { "service.name": "gateway", "deployment.environment.name": "live" };
  const tracerProvider = new NodeTracerProvider({
    resource: resourceFromAttributes(app),
    spanProcessors: [structSpanProcessor(target)],
  });
  try {
    const sdk = new StructSDK();
    sdk.init({ ...target, tracerProvider });
    sdk.getTracer().startSpan("order").end();
    await sdk.shutdown();
    await tracerProvider.forceFlush();
    expect(decodeTraces(sink.to("/v1/traces")[0]!.body)[0]!.resource).toEqual(app);
  } finally {
    await tracerProvider.shutdown();
    await sink.close();
  }
});
