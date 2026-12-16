/**
 * `struct.init()`'s span and log exporters are built like the factories': the host's
 * `OTEL_EXPORTER_OTLP_*` (a vendor's endpoint, headers, timeout, compression and TLS files)
 * never change them or reach Struct's ingest.
 */
import { afterEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

afterEach(() => {
  vi.unstubAllEnvs();
});

describe("struct.init()'s exporters", () => {
  it("never read OTEL_EXPORTER_OTLP_*: the host's vendor endpoint, headers, timeout, compression and TLS files stay out", async () => {
    const struct = await OtlpSink.start();
    const vendor = await OtlpSink.start();
    try {
      vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", vendor.endpoint);
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", `${vendor.endpoint}/v1/traces`);
      vi.stubEnv("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", `${vendor.endpoint}/v1/logs`);
      vi.stubEnv("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer vendor-secret,x-struct-ingest-key=pk-vendor");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-honeycomb-team=vendor-traces");
      vi.stubEnv("OTEL_EXPORTER_OTLP_LOGS_HEADERS", "x-honeycomb-team=vendor-logs");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TIMEOUT", "1");
      vi.stubEnv("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "1");
      vi.stubEnv("OTEL_EXPORTER_OTLP_LOGS_TIMEOUT", "1");
      vi.stubEnv("OTEL_EXPORTER_OTLP_COMPRESSION", "gzip");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CERTIFICATE", "/nonexistent/vendor-ca.pem");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CLIENT_KEY", "/nonexistent/vendor-client.key");
      vi.stubEnv("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE", "/nonexistent/vendor-client.pem");

      const sdk = new StructSDK();
      sdk.init({ ingestKey: "pk-test", endpoint: struct.endpoint, serviceName: "checkout-agent" });
      sdk.getTracer().startSpan("invoke_agent checkout").end();
      sdk.getLogger().emit({ body: "card declined" });
      await sdk.shutdown(10_000);

      for (const path of ["/v1/traces", "/v1/logs"]) {
        const [request] = await struct.waitFor(path);
        expect(request!.headers["x-struct-ingest-key"]).toBe("pk-test");
        expect(request!.headers["content-type"]).toBe("application/x-protobuf");
        expect(request!.headers["authorization"]).toBeUndefined();
        expect(request!.headers["x-honeycomb-team"]).toBeUndefined();
        expect(request!.headers["content-encoding"]).toBeUndefined();
      }
      expect(itemsOf(decodeTraces(struct.to("/v1/traces")[0]!.body)).map((s) => s.name)).toEqual(["invoke_agent checkout"]);
      expect(decodeTraces(struct.to("/v1/traces")[0]!.body)[0]!.resource["service.name"]).toBe("checkout-agent");
      expect(itemsOf(decodeLogs(struct.to("/v1/logs")[0]!.body)).map((r) => r.body)).toEqual(["card declined"]);
      expect(vendor.requests).toEqual([]);
    } finally {
      await struct.close();
      await vendor.close();
    }
  });

  it("reject a malformed endpoint while init() builds them, so a corrected init() still succeeds", async () => {
    const struct = await OtlpSink.start();
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const listeners = process.listenerCount("beforeExit");
    try {
      const sdk = new StructSDK();
      expect(() => sdk.init({ ingestKey: "pk-test", endpoint: "not a url" })).not.toThrow();
      expect(sdk.initialized).toBe(false);
      expect(process.listenerCount("beforeExit")).toBe(listeners);
      expect(warn.mock.calls.map((c) => String(c[0]))).toEqual([
        expect.stringContaining("Struct SDK init failed; SDK disabled"),
      ]);

      sdk.init({ ingestKey: "pk-test", endpoint: struct.endpoint });
      expect(sdk.initialized).toBe(true);
      sdk.getTracer().startSpan("after the fix").end();
      await sdk.shutdown(10_000);
      const [request] = await struct.waitFor("/v1/traces");
      expect(itemsOf(decodeTraces(request!.body)).map((s) => s.name)).toEqual(["after the fix"]);
    } finally {
      warn.mockRestore();
      await struct.close();
    }
  });
});
