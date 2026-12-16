/**
 * No request starts after shutdown returns, retries included. The host's resource
 * settles just before the shutdown deadline, so an export starts; ingest never answers it; the
 * shutdown returns at its deadline; the exporter's retry, due about 4 s later, must not be sent.
 * Retries go straight to the transport beneath the exporter, so closing `export()` alone would
 * not stop them.
 */
import { trace } from "@opentelemetry/api";
import { resourceFromAttributes } from "@opentelemetry/resources";
import { NodeSDK } from "@opentelemetry/sdk-node";
import { afterEach, describe, expect, it } from "vitest";

import { structSpanProcessor } from "../../src/index.js";
import { setFlushTimeoutForTests } from "../../src/otel-factories.js";
import { OtlpSink } from "../helpers/otlp-sink.js";

const BUDGET_MS = 1_000;

afterEach(() => {
  setFlushTimeoutForTests();
});

describe("a resource that settles just before the shutdown deadline, and ingest that never answers", () => {
  it("sends no request, retry or otherwise, after the app's shutdown returns", async () => {
    setFlushTimeoutForTests(BUDGET_MS);
    const sink = await OtlpSink.start({ actions: ["hang"], then: "ok" });
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      let settle!: (value: string) => void;
      const pending = new Promise<string>((resolve) => {
        settle = resolve;
      });
      const sdk = new NodeSDK({
        resource: resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": pending }),
        autoDetectResources: false,
        instrumentations: [],
        spanProcessors: [structSpanProcessor({ ingestKey: "pk-test", endpoint: sink.endpoint })],
      });
      sdk.start();
      trace.getTracer("checkout").startSpan("GET /orders").end();

      const started = performance.now();
      setTimeout(() => settle("eu-west-1"), BUDGET_MS - 200);
      await sdk.shutdown();
      const returnedAt = performance.now();
      expect(returnedAt - started).toBeLessThan(BUDGET_MS + 500);

      // The first attempt went out after the resource settled, and hangs. Its retry would come
      // about 3 s (the attempt cap) plus 1 s of backoff later.
      await new Promise((resolve) => setTimeout(resolve, 6_000));
      const arrivals = sink.to("/v1/traces").map((r) => r.at * 1000);
      expect(arrivals).toHaveLength(1);
      expect(arrivals[0]!).toBeLessThan(returnedAt);
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
      await sink.close();
    }
  }, 15_000);
});
