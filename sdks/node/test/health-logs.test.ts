import { resourceFromAttributes } from "@opentelemetry/resources";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { expect, it, vi } from "vitest";
import { StructSDK } from "../src/core.js";
import { HealthLogProcessor } from "../src/health-logs.js";
import { Health, type HealthLogger } from "../src/observations/runtime/health.js";
import { decodeLogs, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const target = { endpoint: "http://127.0.0.1:1", ingestKey: "pk-test" };
const ok = { status: 200, headers: {}, body: Buffer.alloc(0), overflow: false };
const decode = (body: Buffer) => itemsOf(decodeLogs(body));
const healthOf = (sdk: StructSDK) => new Health(() =>
  (sdk as unknown as { _healthLogger(): HealthLogger })._healthLogger()
);
const msOf = async (work: () => Promise<void>) => {
  const began = performance.now();
  await work();
  return performance.now() - began;
};

it("retries the original health batch without putting fresh state or ordinary logs behind it", async () => {
  const sink = await OtlpSink.start({ actions: ["503:2"] });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.recover("configuration");
    health.report("binding:a", "observation_stopped", "stopped", "a");
    health.report("binding:b", "expired", "expired", "b");
    health.collect();
    await sdk.flush(100);
    const [first] = await sink.waitFor("/v1/logs");
    expect(first.headers["x-struct-ingest-key"]).toBe("pk-test");
    const states = decode(first.body).map(r => r.attributes["struct.observations.reason"]);
    expect(states).toEqual(["configuration_unavailable", "recovered", "stopped", "expired"]);
    health.report("configuration", "http_403", "configuration_forbidden");
    health.collect();
    sdk.getLogger("struct-sdk.observations").emit({ eventName: "struct.observations.health", body: "app log" });
    await sdk.flush(200);
    const [, a, b] = await sink.waitFor("/v1/logs", 3);
    const fresh = [a, b].flatMap(r => decode(r.body));
    expect(fresh).toHaveLength(2);
    expect(fresh.find(r => r.body === "app log")).toBeDefined();
    const warning = fresh.find(r => r.attributes["struct.observations.process_sequence"] === 5);
    expect(warning?.attributes["struct.observations.reason"]).toBe("configuration_forbidden");
    await sdk.flush(4_000);
    const requests = sink.to("/v1/logs");
    expect(requests).toHaveLength(4);
    expect(requests[3].at - first.at).toBeGreaterThanOrEqual(1.99);
    expect(requests[3].body.equals(first.body)).toBe(true);
  } finally {
    await sdk.shutdown(100);
    await sink.close();
  }
});

it("ends a flush at once when the waiting report is due after it, and still sends that report on time", async () => {
  const sink = await OtlpSink.start({ actions: ["503:3"] });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  const debug = vi.spyOn(sdk.getInternalLogger(), "debug");
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    expect(await msOf(() => sdk.flush(2_000))).toBeLessThan(1_000);
    sdk.getLogger("app").emit({ body: "ordinary" });
    expect(await msOf(() => sdk.flush(2_000))).toBeLessThan(1_000);
    const waited = debug.mock.calls.map(([line]) => Number(/flush stopped waiting after (\d+)ms/.exec(line)?.[1]));
    expect(waited).toHaveLength(2);
    expect(Math.max(...waited)).toBeLessThan(1_000);
    expect(sink.to("/v1/logs")).toHaveLength(2);
    const [first, ordinary, retry] = await sink.waitFor("/v1/logs", 3);
    expect(decode(ordinary.body)[0].body).toBe("ordinary");
    expect(retry.at - first.at).toBeGreaterThanOrEqual(2.99);
    expect(retry.body.equals(first.body)).toBe(true);
  } finally {
    await sdk.shutdown(100);
    await sink.close();
  }
});

it("keeps a flush waiting for a report that is due before it ends", async () => {
  const sink = await OtlpSink.start({ actions: ["503:1"] });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    await sdk.flush(4_000);
    const [first, retry] = sink.to("/v1/logs");
    expect(retry.answeredAt).toBeDefined();
    expect(retry.at - first.at).toBeGreaterThanOrEqual(0.99);
    expect(retry.body.equals(first.body)).toBe(true);
  } finally {
    await sdk.shutdown(100);
    await sink.close();
  }
});

it("ends shutdown without waiting for a report that is due after its deadline", async () => {
  const sink = await OtlpSink.start({ actions: ["503:3"] });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    await sdk.flush(500);
    expect(sink.to("/v1/logs")).toHaveLength(1);
    sdk.getLogger("app").emit({ body: "ordinary" });
    expect(await msOf(() => sdk.shutdown(2_000))).toBeLessThan(1_000);
    expect(sink.to("/v1/logs")).toHaveLength(2);
  } finally {
    await sink.close();
  }
});

it("starts the minute at first send, respects Retry-After across flushes and clips the final attempt", async () => {
  let now = 0;
  const attempts: number[] = [];
  const processor = new HealthLogProcessor(target, async request => {
    attempts.push(request.timeoutMs);
    return { ...ok, status: 429, headers: { "retry-after": "45" } };
  }, () => now);
  const provider = new LoggerProvider({ processors: [processor] });
  try {
    provider.getLogger("test").emit({ body: "one" });
    now = 70_000;
    expect(await processor.flushWithin(50)).toBe(false);
    now += 44_000;
    expect(await processor.flushWithin(20)).toBe(false);
    expect(attempts).toEqual([3_000]);
    now += 15_500;
    expect(await processor.flushWithin(500)).toBe(true);
    expect(attempts).toEqual([3_000, 500]);
    now += 60_000;
    await processor.forceFlush();
    expect(attempts).toHaveLength(2);
  } finally {
    await provider.shutdown();
  }
});

it("stops after the deadline even when a retry timer wakes late, and never retries a permanent rejection", async () => {
  let now = 0;
  const attempts: string[] = [];
  const processor = new HealthLogProcessor(target, async request => {
    attempts.push(String(decode(request.body!)[0].body));
    return { ...ok, status: attempts.length === 1 ? 503 : 400 };
  }, () => now);
  const provider = new LoggerProvider({ processors: [processor] });
  try {
    const logger = provider.getLogger("test");
    logger.emit({ body: "old" });
    expect(await processor.flushWithin(50)).toBe(false);
    now += 60_000;
    logger.emit({ body: "new" });
    expect(await processor.flushWithin(500)).toBe(true);
    expect(attempts).toEqual(["old", "new"]);
  } finally {
    await provider.shutdown();
  }
});

it("shares the sender between fresh batches and retries when both are ready", async () => {
  let now = 0;
  const attempts: string[] = [];
  const processor = new HealthLogProcessor(target, async request => {
    attempts.push(String(decode(request.body!)[0].body));
    return now === 0 ? { ...ok, status: 503, headers: { "retry-after": "1" } } : ok;
  }, () => now);
  const provider = new LoggerProvider({ processors: [processor] });
  try {
    const logger = provider.getLogger("test");
    for (const body of ["old-a", "old-b"]) {
      logger.emit({ body });
      expect(await processor.flushWithin(50)).toBe(false);
    }
    now = 2_000;
    logger.emit({ body: "new-a" });
    const flush = processor.forceFlush();
    logger.emit({ body: "new-b" });
    await processor.forceFlush();
    await flush;
    expect(attempts).toEqual(["old-a", "old-b", "old-a", "new-a", "old-b", "new-b"]);
  } finally {
    await provider.shutdown();
  }
});

it("bounds pending records and bytes including an active send and releases capacity after delivery", async () => {
  const batches: number[][] = [];
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  const processor = new HealthLogProcessor(target, async request => {
    batches.push(decode(request.body!).map(r => Number(r.body)));
    await held;
    return ok;
  });
  const provider = new LoggerProvider({ processors: [processor] });
  try {
    const logger = provider.getLogger("test");
    for (let i = 0; i < 520; i++) logger.emit({ body: i });
    expect(await processor.flushWithin(100)).toBe(false);
    expect(batches).toHaveLength(1);
    release();
    await processor.forceFlush();
    expect(batches.map(b => b.length)).toEqual([100, 100, 100, 100, 100, 12]);
    expect(batches.flat()).toEqual(Array.from({ length: 512 }, (_, i) => i));
    logger.emit({ body: "x".repeat(4 * 1024 * 1024) });
    logger.emit({ body: 999 });
    await processor.forceFlush();
    expect(batches[6]).toEqual([999]);
  } finally {
    release();
    await provider.shutdown();
  }
});

it("counts encoded bytes across retries, active sends and fresh records until each batch leaves", async () => {
  const MiB = 1024 * 1024;
  let now = 0;
  const sizes: number[] = [];
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  const processor = new HealthLogProcessor(target, async request => {
    sizes.push(request.body!.length);
    if (sizes.length === 2) return { ...ok, status: 503, headers: { "retry-after": "45" } };
    if (sizes.length === 3) {
      await held;
      return { ...ok, status: 400 };
    }
    return ok;
  }, () => now);
  const provider = new LoggerProvider({
    resource: resourceFromAttributes({ "service.name": "s".repeat(32 * 1024) }),
    processors: [processor],
  });
  try {
    const logger = provider.getLogger("test");
    logger.emit({ body: "x".repeat(MiB) });
    await processor.forceFlush();
    const overhead = sizes[0] - MiB;
    const emit = (bytes: number) => logger.emit({ body: "x".repeat(bytes - overhead) });

    emit(MiB);
    expect(await processor.flushWithin(50)).toBe(false);
    emit(MiB);
    expect(await processor.flushWithin(50)).toBe(false);
    expect(sizes.slice(1)).toEqual([MiB, MiB]);
    emit(MiB);
    emit(MiB + 1);
    emit(MiB);
    logger.emit({ body: "over limit" });
    release();
    expect(await processor.flushWithin(100)).toBe(false);
    expect(sizes.slice(1)).toEqual([MiB, MiB, 2 * MiB]);

    for (let i = 0; i < 3; i++) emit(MiB);
    logger.emit({ body: "retry still retained" });
    expect(await processor.flushWithin(100)).toBe(false);
    expect(sizes.at(-1)).toBe(3 * MiB);
    now = 60_000;
    expect(await processor.flushWithin(500)).toBe(true);
    for (let i = 0; i < 4; i++) emit(MiB);
    await processor.forceFlush();
    expect(sizes.slice(1)).toEqual([MiB, MiB, 2 * MiB, 3 * MiB, 4 * MiB]);
  } finally {
    release();
    await provider.shutdown();
  }
});

it("releases capacity when Retry-After exceeds positive remaining time, even across flushes", async () => {
  let now = 0;
  const attempts: string[] = [];
  const processor = new HealthLogProcessor(target, async request => {
    attempts.push(String(decode(request.body!)[0].body).slice(0, 1));
    return { ...ok, status: 429, headers: { "retry-after": "60" } };
  }, () => now);
  const provider = new LoggerProvider({ processors: [processor] });
  try {
    const logger = provider.getLogger("test");
    for (const marker of ["a", "b"]) {
      logger.emit({ body: marker.repeat(3 * 1024 * 1024) });
      expect(await processor.flushWithin(500)).toBe(true);
    }
    now = 59_000;
    await processor.forceFlush();
    expect(attempts).toEqual(["a", "b"]);
  } finally {
    await provider.shutdown();
  }
});

it.each(["reset", "trickle"])("recovers after a %s without blocking ordinary logs", async action => {
  const sink = await OtlpSink.start({ actions: [action] });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    const flushing = sdk.flush(6_000);
    const [first] = await sink.waitFor("/v1/logs");
    sdk.getLogger("app").emit({ body: "ordinary" });
    await sdk.flush(200);
    await flushing;
    const requests = sink.to("/v1/logs");
    expect(requests).toHaveLength(3);
    const [, ordinary, retry] = requests;
    expect(decode(first.body)[0].eventName).toBe("struct.observations.health");
    expect(decode(ordinary.body)[0].body).toBe("ordinary");
    expect(ordinary.answeredAt).toBeLessThan(retry.at);
    expect(first.socketClosedAt).toBeLessThan(retry.at);
    if (action === "trickle") {
      expect(first.socketClosedAt! - first.at).toBeGreaterThan(2.8);
      expect(first.socketClosedAt! - first.at).toBeLessThan(4);
      expect(ordinary.answeredAt).toBeLessThan(first.socketClosedAt!);
    }
    expect(retry.body.equals(first.body)).toBe(true);
    expect(retry.answeredAt).toBeDefined();
  } finally {
    await sdk.shutdown(100);
    await sink.close();
  }
});

it("cuts off an active health response and cancels waiting flushes at the SDK shutdown deadline", async () => {
  const sink = await OtlpSink.start({ then: "trickle" });
  const sdk = new StructSDK();
  sdk.init({ ...target, endpoint: sink.endpoint, observations: false, instrumentations: false });
  try {
    const health = healthOf(sdk);
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    const flushing = sdk.flush(30_000);
    await sink.waitFor("/v1/logs");
    await sdk.shutdown(100);
    await flushing;
    await vi.waitFor(() => expect(sink.closedTrickles).toBe(1));
    expect(sink.requests).toHaveLength(1);
  } finally {
    await sink.close();
  }
});
