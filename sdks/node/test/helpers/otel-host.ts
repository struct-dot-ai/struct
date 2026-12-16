/**
 * Shared steps for the host tests in `test/otel-hosts/`: each plugs Struct's factories into one
 * real OpenTelemetry setup, alongside the host's own exporters, and checks both ends.
 */
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { expect } from "vitest";

import {
  decodeMetrics,
  decodeTraces,
  itemsOf,
  OTLP_DELTA,
  type DecodedSpan,
  type OtlpSink,
} from "./otlp-sink.js";

/** `require` from an npm fixture kept outside the pnpm workspace (see `install:compat` and `install:vendors`). */
export function fixtureRequire(name: "otel-v3" | "otel-vendors"): NodeJS.Require {
  return createRequire(new URL(`../fixtures/${name}/package.json`, import.meta.url));
}

/** The installed version of `pkg` in a fixture (its exports maps don't expose `package.json`). */
export function fixtureVersion(name: "otel-v3" | "otel-vendors", pkg: string): string {
  const manifest = new URL(`../fixtures/${name}/node_modules/${pkg}/package.json`, import.meta.url);
  return (JSON.parse(readFileSync(manifest, "utf8")) as { version: string }).version;
}

/** Whether this Node.js satisfies `>=major.minor`. */
export function nodeAtLeast(major: number, minor = 0): boolean {
  const [currentMajor, currentMinor] = process.versions.node.split(".").map(Number) as [number, number];
  return currentMajor > major || (currentMajor === major && currentMinor >= minor);
}

interface FlushableMeterProvider {
  getMeter(name: string): { createCounter(name: string): { add(value: number): void } };
  forceFlush(): Promise<void>;
}

/** Adds 3 to the app's counter `orders`, flushes the app's meter provider, adds 2, flushes again. */
export async function countOrdersTwice(meterProvider: unknown): Promise<void> {
  const provider = meterProvider as FlushableMeterProvider;
  const orders = provider.getMeter("checkout").createCounter("orders");
  orders.add(3);
  await provider.forceFlush();
  orders.add(2);
  await provider.forceFlush();
}

/** The values of `orders` Struct received, in order, after checking each is delta. */
export function structOrderValues(sink: OtlpSink): number[] {
  const orders = sink
    .to("/v1/metrics")
    .flatMap((r) => itemsOf(decodeMetrics(r.body)))
    .filter((m) => m.name === "orders" && m.values.length > 0);
  for (const metric of orders) expect(metric.temporality).toBe(OTLP_DELTA);
  return orders.flatMap((m) => m.values);
}

interface InMemoryMetrics {
  getMetrics(): Array<{
    scopeMetrics: Array<{ metrics: Array<{ descriptor: { name: string }; dataPoints: Array<{ value: unknown }> }> }>;
  }>;
}

/** The values of `orders` the host's own in-memory metric exporter received, in order. */
export function hostOrderValues(exporter: unknown): number[] {
  return (exporter as InMemoryMetrics)
    .getMetrics()
    .flatMap((rm) => rm.scopeMetrics.flatMap((sm) => sm.metrics))
    .filter((m) => m.descriptor.name === "orders")
    .flatMap((m) => m.dataPoints.map((p) => p.value as number));
}

/** A span as the host's in-memory exporter saw it. */
export interface HostSpan {
  name: string;
  spanContext(): { traceId: string; spanId: string };
  attributes: Record<string, unknown>;
}

/** Every span Struct received, from all its `/v1/traces` requests. */
export function structSpans(sink: OtlpSink): DecodedSpan[] {
  return sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
}

/**
 * The host's exporter got the app's spans as the app made them, and Struct got the same spans:
 * the same ids, names and attributes, with nothing of Struct's added.
 */
export function expectSameSpans(hostSpans: HostSpan[], struct: DecodedSpan[], appAttributes: Record<string, Record<string, unknown>>): void {
  expect(hostSpans.map((s) => s.name).sort()).toEqual(Object.keys(appAttributes).sort());
  for (const span of hostSpans) {
    expect(span.attributes).toMatchObject(appAttributes[span.name]!);
    expect(Object.keys(span.attributes).filter((k) => k.startsWith("struct."))).toEqual([]);
    const twin = struct.find((s) => s.spanId === span.spanContext().spanId);
    expect(twin, span.name).toBeDefined();
    expect(twin!.traceId).toBe(span.spanContext().traceId);
    expect(twin!.name).toBe(span.name);
    expect(twin!.attributes).toEqual(span.attributes);
  }
  expect(struct).toHaveLength(hostSpans.length);
  expect(new Set(struct.map((s) => s.traceId)).size).toBe(1);
}
