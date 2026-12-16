import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { gunzipSync } from "node:zlib";

import { afterAll, afterEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../../src/core.js";
import {
  DEFAULT_OBSERVATION_POLL_INTERVAL_MS,
  MIN_OBSERVATION_POLL_INTERVAL_MS,
  OBSERVATIONS_POLL_INTERVAL_ENV,
  resolveObservationPollIntervalMs,
} from "../../src/observations/options.js";
import { ConfigClient } from "../../src/observations/runtime/config-client.js";
import { startObservations } from "../../src/observations/runtime/index.js";
import { transform } from "../../src/observations/transform/index.js";
import { cleanupHarness, compile, configPackage, decode, ENVIRONMENT, SERVICE } from "./runtime-harness.js";

describe("Observations poll interval configuration", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  afterAll(() => {
    cleanupHarness();
  });

  it("defaults to 2000ms when neither option nor env var is provided", () => {
    expect(DEFAULT_OBSERVATION_POLL_INTERVAL_MS).toBe(2_000);
    expect(MIN_OBSERVATION_POLL_INTERVAL_MS).toBe(500);
    expect(resolveObservationPollIntervalMs(undefined, undefined)).toBe(2_000);
    expect(resolveObservationPollIntervalMs(undefined, "")).toBe(2_000);
    expect(resolveObservationPollIntervalMs(undefined, "   ")).toBe(2_000);
  });

  it("reads STRUCT_OBSERVATIONS_POLL_INTERVAL_MS and trims whitespace", () => {
    expect(OBSERVATIONS_POLL_INTERVAL_ENV).toBe("STRUCT_OBSERVATIONS_POLL_INTERVAL_MS");
    expect(resolveObservationPollIntervalMs(undefined, "5000")).toBe(5_000);
    expect(resolveObservationPollIntervalMs(undefined, " 1500 ")).toBe(1_500);
    expect(resolveObservationPollIntervalMs(undefined, "500")).toBe(500);
  });

  it("explicit InitOptions.observationPollIntervalMs wins over env var", () => {
    expect(resolveObservationPollIntervalMs(3_500, "10000")).toBe(3_500);
    expect(resolveObservationPollIntervalMs(750, "5000")).toBe(750);
  });

  it("clamps positive values below the lower bound to 500ms", () => {
    expect(resolveObservationPollIntervalMs(1, undefined)).toBe(500);
    expect(resolveObservationPollIntervalMs(100, undefined)).toBe(500);
    expect(resolveObservationPollIntervalMs(499, undefined)).toBe(500);
    expect(resolveObservationPollIntervalMs(undefined, "100")).toBe(500);
    expect(resolveObservationPollIntervalMs(undefined, "250")).toBe(500);
  });

  it("falls back to default 2000ms for invalid, non-positive, or non-finite values", () => {
    for (const invalid of [0, -1, -500, Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, "5000" as unknown]) {
      expect(resolveObservationPollIntervalMs(invalid, "9000")).toBe(2_000);
    }
    for (const invalidEnv of ["0", "-10", "NaN", "Infinity", "not-a-number"]) {
      expect(resolveObservationPollIntervalMs(undefined, invalidEnv)).toBe(2_000);
    }
  });

  it("caps extremely large intervals at Node's max timer delay even after +20% jitter", async () => {
    expect(resolveObservationPollIntervalMs(1e12, undefined)).toBe(2_147_483_647);
    expect(resolveObservationPollIntervalMs(undefined, "999999999999")).toBe(2_147_483_647);

    // Deterministic check: random() === 1 produces 1.2x interval; ConfigClient must clamp <= 2_147_483_647
    // so Node's setTimeout never overflows to a 1 ms timer.
    const client = new ConfigClient({
      apiUrl: "http://127.0.0.1:1",
      apiKey: "sk-test",
      service: "svc",
      environment: "test",
      identity: {},
      intervalMs: 2_147_483_647,
      random: () => 1,
      send: async () => ({
        status: 200,
        headers: { etag: 'W/"1"' },
        body: Buffer.from(
          JSON.stringify({
            format: "struct-config/1",
            scope: { scopeId: "sc-1", service: "svc", environment: "test", incarnation: "inc-1" },
            kind: "disabled",
            reason: { code: "off", message: "off" },
          })
        ),
        overflow: false,
      }),
      onPackage: () => null,
      onDisabled: () => undefined,
      onSuccess: () => undefined,
      onFailure: () => undefined,
    });
    const nextDelay = await (client as unknown as { pollGuarded(gen: number): Promise<number> }).pollGuarded(0);
    expect(nextDelay).toBe(2_147_483_647);
    client.stop();
  });

  it("wires observationPollIntervalMs and STRUCT_OBSERVATIONS_POLL_INTERVAL_MS into ConfigClient", async () => {
    const send = async () => ({ status: 503, headers: {}, body: Buffer.alloc(0), overflow: false });
    const base = {
      apiUrl: "http://127.0.0.1:1",
      apiKey: "sk-runtime-test",
      endpoint: "http://127.0.0.1:1",
      service: "svc",
      environment: "test",
      resource: {},
      sdkVersion: "0.0.0-test",
      logger: () => undefined,
      send,
    };

    const fromOption = startObservations({
      ...base,
      env: { [OBSERVATIONS_POLL_INTERVAL_ENV]: "9000" },
      observationPollIntervalMs: 4_200,
    });
    expect("runtime" in fromOption).toBe(true);
    if ("runtime" in fromOption) {
      await fromOption.runtime.ready;
      const client = (fromOption.runtime as unknown as { client?: { interval: number } }).client;
      expect(client?.interval).toBe(4_200);
      fromOption.runtime.stop();
    }

    const fromEnv = startObservations({
      ...base,
      env: { [OBSERVATIONS_POLL_INTERVAL_ENV]: "200" },
    });
    expect("runtime" in fromEnv).toBe(true);
    if ("runtime" in fromEnv) {
      await fromEnv.runtime.ready;
      const client = (fromEnv.runtime as unknown as { client?: { interval: number } }).client;
      expect(client?.interval).toBe(500);
      fromEnv.runtime.stop();
    }
  });

  it("polls a real local HTTP server with an active Observations artifact across 304, 503 Retry-After, recovery, and clean stop", async () => {
    // Transform a real guarded function and compile a real SIL Observation definition capturing argument + return value.
    const transformed = transform("'use strict';\nfunction computePrice(units) { return units * 10; }\nexports.computePrice = computePrice;\n", {
      filename: "src/poll-cadence.js",
      packageName: "@acme/poll",
      pathInPackage: "src/poll-cadence.js",
      format: "commonjs",
    });
    expect("unchanged" in transformed).toBe(false);
    if ("unchanged" in transformed) throw new Error(transformed.reason);
    const modExports: { computePrice?: (units: number) => number } = {};
    new Function("exports", transformed.code)(modExports);
    const computePrice = modExports.computePrice!;

    const compiled = compile([
      {
        observation: "obs_poll_cadence",
        definition: {
          target: { module: "@acme/poll/src/poll-cadence.js", symbol: "computePrice" },
          at: { event: "return" },
          capture: {
            units: { read: "args['units']", type: "int" },
            total: { read: "result", type: "int" },
          },
          emit: {
            event: {
              name: "poll.cadence.result",
              attributes: {
                units: { field: "units" },
                total: { field: "total" },
              },
            },
          },
        },
      },
    ]);
    const pkg = configPackage(compiled, [
      { id: "obs_poll_cadence", definitions: [compiled[0]!.record.artifact.definition_id] },
    ]);

    const timestamps: number[] = [];
    const batches: Uint8Array[] = [];
    let inflight = 0;
    let maxInflight = 0;
    let configCalls = 0;

    const server = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        const url = new URL(req.url ?? "/", "http://127.0.0.1");
        if (req.method === "POST" && url.pathname === "/v1/observations/batches") {
          batches.push(new Uint8Array(gunzipSync(Buffer.concat(chunks))));
          res.writeHead(202).end();
          return;
        }
        if (url.pathname.startsWith("/api/observations/runtime/artifacts/")) {
          res.writeHead(200, { "content-type": "application/gzip" }).end(pkg.payload);
          return;
        }
        if (!url.pathname.startsWith("/api/observations/runtime/config")) {
          res.writeHead(200).end();
          return;
        }
        inflight++;
        if (inflight > maxInflight) maxInflight = inflight;
        timestamps.push(performance.now());
        configCalls++;
        const finish = (status: number, headers: Record<string, string>, body: string) => {
          res.writeHead(status, headers);
          res.end(body);
          inflight--;
        };
        if (configCalls === 1) {
          finish(
            200,
            { "content-type": "application/json", etag: 'W/"art_poll_1"' },
            JSON.stringify({
              format: "struct-config/1",
              scope: { tenantId: "t_1", service: SERVICE, environment: ENVIRONMENT, incarnation: "inc_1" },
              kind: "full",
              result: { revision: 1, artifactId: "art_poll_1" },
              head: { revision: 1 },
              compressedBytes: pkg.compressedBytes,
              decodedBytes: pkg.decodedBytes,
              payloadSha256: pkg.payloadSha256,
              serverNow: new Date().toISOString(),
            })
          );
        } else if (configCalls === 2 || configCalls === 3) {
          finish(304, {}, "");
        } else if (configCalls === 4) {
          finish(503, { "retry-after": "1" }, '{"detail":{"code":"configuration_unavailable"}}');
        } else {
          finish(304, {}, "");
        }
      });
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const port = (server.address() as AddressInfo).port;
    const apiUrl = `http://127.0.0.1:${port}`;
    try {
      const sdk = new StructSDK();
      sdk.init({
        ingestKey: "sk-runtime-test",
        endpoint: apiUrl,
        apiUrl,
        serviceName: SERVICE,
        environment: ENVIRONMENT,
        observationPollIntervalMs: 500,
      });
      // Wait for at least 5 polls (200 + artifact -> 304 -> 304 -> 503 Retry-After: 1s -> 304 recovery),
      // continuously invoking the guarded function so active Observations capture real arguments and results.
      const caller = setInterval(() => {
        expect(computePrice(7)).toBe(70);
      }, 100);
      try {
        await vi.waitFor(() => expect(timestamps.length).toBeGreaterThanOrEqual(5), { timeout: 8_000, interval: 50 });
      } finally {
        clearInterval(caller);
      }
      await sdk.flush(2_000);
      await sdk.shutdown(1_000);
      const countAtShutdown = timestamps.length;
      await new Promise((resolve) => setTimeout(resolve, 700));

      expect(maxInflight).toBe(1);
      // No polls after shutdown.
      expect(timestamps.length).toBe(countAtShutdown);
      // Successful 500ms intervals with +-20% jitter sit in [350ms, 800ms] (allowing scheduler slack).
      const gap1 = timestamps[1]! - timestamps[0]!;
      const gap2 = timestamps[2]! - timestamps[1]!;
      expect(gap1).toBeGreaterThanOrEqual(350);
      expect(gap1).toBeLessThanOrEqual(800);
      expect(gap2).toBeGreaterThanOrEqual(350);
      expect(gap2).toBeLessThanOrEqual(800);
      // 503 with Retry-After: 1 waited at least ~900ms before the recovery poll.
      const retryGap = timestamps[4]! - timestamps[3]!;
      expect(retryGap).toBeGreaterThanOrEqual(900);

      // Verify real decoded Observation events with captured arg and return value arrived at ingest.
      expect(batches.length).toBeGreaterThan(0);
      const decodedEvents = batches.flatMap((b) => decode(b, compiled));
      expect(decodedEvents.length).toBeGreaterThan(0);
      expect(decodedEvents[0]).toMatchObject({
        event: "poll.cadence.result",
        observation: "obs_poll_cadence",
        fields: { units: { int: "7" }, total: { int: "70" } },
      });
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  }, 20_000);

  it("accepts observationPollIntervalMs on struct.init() and isolates a hostile getter", async () => {
    vi.stubEnv(OBSERVATIONS_POLL_INTERVAL_ENV, "3000");
    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "sk-runtime-test",
      endpoint: "http://127.0.0.1:1",
      apiUrl: "http://127.0.0.1:1",
      serviceName: "svc",
      environment: "test",
      observationPollIntervalMs: 1_200,
    });
    const runtime = (sdk as unknown as { _observations?: { ready: Promise<void>; client?: { interval: number } } })._observations;
    expect(runtime).toBeDefined();
    await runtime!.ready;
    expect(runtime!.client?.interval).toBe(1_200);
    await sdk.shutdown(100);

    const hostileOpts: Record<string, unknown> = {
      ingestKey: "pk-test",
      endpoint: "http://127.0.0.1:1",
    };
    Object.defineProperty(hostileOpts, "observationPollIntervalMs", {
      get() {
        throw new Error("hostile poll interval getter");
      },
    });
    const hostileSdk = new StructSDK();
    expect(() => hostileSdk.init(hostileOpts as never)).not.toThrow();
    expect(hostileSdk.initialized).toBe(true);
    await hostileSdk.shutdown(100);
  });
});
