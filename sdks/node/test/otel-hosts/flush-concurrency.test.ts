/**
 * The bounds on flushing hold when flushes overlap, and when Struct's own debug
 * logging throws.
 */
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

import { MeterProvider } from "@opentelemetry/sdk-metrics";
import { afterEach, describe, expect, it } from "vitest";

import { structMetricReader } from "../../src/index.js";
import { setFlushTimeoutForTests } from "../../src/otel-factories.js";
import { decodeMetrics, itemsOf, OtlpSink } from "../helpers/otlp-sink.js";

afterEach(() => {
  setFlushTimeoutForTests();
});

describe("overlapping metric flushes", () => {
  it("each resolve within the budget from when they were called, and the second's values still export", async () => {
    setFlushTimeoutForTests(1_000);
    const sink = await OtlpSink.start({ then: "ok:0.7" });
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      const meterProvider = new MeterProvider({
        readers: [structMetricReader({ ingestKey: "pk-test", endpoint: sink.endpoint })],
      });
      const orders = meterProvider.getMeter("checkout").createCounter("orders");
      orders.add(3);
      const startedA = performance.now();
      const flushA = meterProvider.forceFlush().then(() => performance.now() - startedA);
      await sink.waitFor("/v1/metrics", 1);
      orders.add(2);
      const startedB = performance.now();
      const flushB = meterProvider.forceFlush().then(() => performance.now() - startedB);

      const [tookA, tookB] = await Promise.all([flushA, flushB]);
      expect(tookA).toBeLessThan(1_300);
      expect(tookB).toBeLessThan(1_300);

      // B's follow-up flush collects after A and exports its 2, after B's caller returned.
      const requests = await sink.waitFor("/v1/metrics", 2);
      const values = requests
        .flatMap((r) => itemsOf(decodeMetrics(r.body)))
        .filter((m) => m.name === "orders")
        .flatMap((m) => m.values);
      expect(values).toEqual([3, 2]);
      await meterProvider.shutdown();
      expect(unhandled).toEqual([]);
    } finally {
      process.off("unhandledRejection", onUnhandled);
      await sink.close();
    }
  }, 15_000);
});

describe("a throwing console.debug with Struct's debug lines on", () => {
  it("never leaves an expired flush looking alive: repeated flushes and shutdown stay bounded, and timers keep running", () => {
    const child = fileURLToPath(new URL("../helpers/throwing-debug-child.ts", import.meta.url));
    const packageDir = fileURLToPath(new URL("../..", import.meta.url));
    const result = spawnSync(process.execPath, ["--import", "tsx", child, "http://127.0.0.1:9"], {
      cwd: packageDir,
      encoding: "utf8",
      timeout: 12_000,
      killSignal: "SIGKILL",
    });
    expect(result.signal, result.stderr).toBeNull();
    expect(result.status, result.stderr).toBe(0);
    const line = result.stdout.trim().split("\n").at(-1)!;
    const { flushes, shutdown, ticks } = JSON.parse(line) as { flushes: number[]; shutdown: number; ticks: number };
    expect(flushes).toHaveLength(5);
    expect(flushes[0]!).toBeLessThan(700);
    // The first flush expired (its deadline line threw); later ones return at once, not waiting
    // on the same stuck work again.
    for (const took of flushes.slice(1)) expect(took).toBeLessThan(100);
    expect(shutdown).toBeLessThan(1_200);
    // An independent 20 ms timer kept firing through the flushes.
    expect(ticks).toBeGreaterThan(5);
  }, 20_000);
});
