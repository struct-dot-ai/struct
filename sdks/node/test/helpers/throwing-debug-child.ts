/**
 * Child process for `test/otel-hosts/flush-concurrency.test.ts`: Struct's debug lines on
 * (`STRUCT_SDK_LOG=1`), a `console.debug` that throws, a resource that never settles, and
 * repeated metric flushes. A flush whose deadline logging threw must still count as expired,
 * or later flushes can spin in an endless microtask loop that starves every timer. Prints one
 * JSON line with the flush and shutdown durations and how often an independent timer ran.
 * Run with `node --import tsx <this file> <endpoint>`.
 */
process.env.STRUCT_SDK_LOG = "1";
console.debug = () => {
  throw new Error("hostile console.debug");
};

const { resourceFromAttributes } = await import("@opentelemetry/resources");
const { MeterProvider } = await import("@opentelemetry/sdk-metrics");
const { structMetricReader } = await import("../../src/index.js");
const { setFlushTimeoutForTests } = await import("../../src/otel-factories.js");

setFlushTimeoutForTests(200);
let ticks = 0;
const interval = setInterval(() => {
  ticks += 1;
}, 20);

const meterProvider = new MeterProvider({
  resource: resourceFromAttributes({ "service.name": "checkout-api", "cloud.region": new Promise<string>(() => {}) }),
  readers: [structMetricReader({ ingestKey: "pk-test", endpoint: process.argv[2] })],
});
meterProvider.getMeter("checkout").createCounter("orders").add(3);

const flushes: number[] = [];
for (let i = 0; i < 5; i += 1) {
  const started = performance.now();
  await meterProvider.forceFlush();
  flushes.push(performance.now() - started);
}
const started = performance.now();
await meterProvider.shutdown();
const shutdown = performance.now() - started;
clearInterval(interval);
console.log(JSON.stringify({ flushes, shutdown, ticks }));
process.exit(0);
