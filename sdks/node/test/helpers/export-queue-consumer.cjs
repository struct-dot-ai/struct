"use strict";
/**
 * Child process for `test/cjs-consumer.test.ts`: an app on the SDK's built CommonJS entry whose
 * span processor exports to an ingest that keeps every response open and trickling. With the
 * batch export timeout at 1 s and the waiting-batch limit at 20, it emits distinct spans and
 * flushes for at least 8 s, sampling the exporter's queue and the heap after
 * GC and the flushes attached to unsettled exports, stops, and lets waiting batches expire. It
 * then prints "end responses" and waits for the parent to finish them, flushes 100 new spans,
 * and shuts down. It prints "shutdown returned" once `shutdown()` resolves, then one JSON line.
 * Usage: node --expose-gc export-queue-consumer.cjs <sdk commonjs dir> <ingest endpoint>
 */
const path = require("node:path");
const { BasicTracerProvider } = require("@opentelemetry/sdk-trace-base");

const [, , dist, endpoint] = process.argv;
const { structSpanProcessor } = require(path.join(dist, "index.js"));
const exporters = require(path.join(dist, "exporters.js"));
const factories = require(path.join(dist, "otel-factories.js"));

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const heapAfterGc = () => {
  global.gc();
  global.gc();
  return process.memoryUsage().heapUsed;
};

async function main() {
  exporters.setBatchExportTimeoutForTests(1_000);
  exporters.setMaxWaitingExportsForTests(20);
  factories.setFlushTimeoutForTests(500);

  const processor = structSpanProcessor({ ingestKey: "pk-test", endpoint });
  const tracer = new BasicTracerProvider({ spanProcessors: [processor] }).getTracer("load");
  const queue = processor.life.exportQueue;

  let maxActive = 0;
  let maxWaiting = 0;
  let maxFlushWaiters = 0;
  let flushes = 0;
  const sample = () => {
    maxActive = Math.max(maxActive, queue.active);
    maxWaiting = Math.max(maxWaiting, queue.waiting);
    maxFlushWaiters = Math.max(maxFlushWaiters, queue.flushWaiters);
  };
  const heap = [];
  let n = 0;
  const started = Date.now();
  let nextHeapAt = 2_000;
  // Thirty flushes take 150 batches. Their 50 ms pauses alone consume 7.5 s,
  // so allow for span creation, GC and timer delays on slower runners. Keep
  // the full stress window and bound the extra time under the child timeout.
  while (Date.now() - started < 15_000 && (Date.now() - started < 8_000 || flushes < 30)) {
    for (let i = 0; i < 100; i += 1) {
      n += 1;
      // A distinct 1 KB attribute, so retained spans show in the heap.
      tracer.startSpan(`span ${n}`, { attributes: { payload: `${n}:`.padEnd(1_024, "x") } }).end();
    }
    if (n % 500 === 0) {
      flushes += 1;
      void processor.forceFlush();
    }
    sample();
    if (Date.now() - started >= nextHeapAt) {
      heap.push(heapAfterGc());
      nextHeapAt += 2_000;
    }
    await pause(50);
  }
  sample();
  heap.push(heapAfterGc());
  const waitingAtStop = queue.waiting;

  await pause(2_500); // longer than the batch export timeout
  const waitingAfterExpiry = queue.waiting;
  // A flush started just before the stop is still within its own timeout: wait for it.
  for (let i = 0; i < 100 && queue.flushWaiters > 0; i += 1) await pause(50);
  const flushWaitersAfterExpiry = queue.flushWaiters;
  const heapAfterExpiry = heapAfterGc();

  // Recovery: once ingest finishes its responses, a flush exports new spans promptly.
  console.log("end responses");
  for (let i = 0; i < 100 && queue.active > 0; i += 1) await pause(50);
  const activeAfterResponses = queue.active;
  for (let i = 0; i < 100; i += 1) tracer.startSpan(`recovered ${i}`).end();
  const recoverStarted = Date.now();
  await processor.forceFlush();
  const recoveredFlushMs = Date.now() - recoverStarted;

  const shutdownStarted = Date.now();
  await processor.shutdown();
  const shutdownMs = Date.now() - shutdownStarted;
  console.log("shutdown returned");
  const waitingAfterShutdown = queue.waiting;
  await pause(1_500);

  console.log(
    JSON.stringify({
      spans: n,
      maxActive,
      maxWaiting,
      waitingAtStop,
      waitingAfterExpiry,
      waitingAfterShutdown,
      flushes,
      maxFlushWaiters,
      flushWaitersAfterExpiry,
      activeAfterResponses,
      recoveredFlushMs,
      heap,
      heapAfterExpiry,
      shutdownMs,
    })
  );
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(err);
    process.exit(1);
  }
);
