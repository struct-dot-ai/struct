"use strict";
/**
 * Child process for `test/cjs-consumer.test.ts`: an app on the SDK's built CommonJS entry whose
 * span and log processors export to an ingest that keeps every response open and trickling. With
 * the batch export timeout at 1 s and the flush budget at 500 ms, for 6 s it records distinct
 * spans and log records (1 KB attribute each) on a new resource every 20 ms whose async attribute
 * settles 5 ms later, flushing every 250 ms, and samples the drains queued and the heap after GC.
 * It then prints "end responses", waits for the parent to finish them, records 50 more of each on
 * a new pending resource, flushes, and shuts down; then prints one JSON line.
 * Usage: node --expose-gc resource-churn-consumer.cjs <sdk commonjs dir> <ingest endpoint>
 */
const path = require("node:path");
const { resourceFromAttributes } = require("@opentelemetry/resources");
const { LoggerProvider } = require("@opentelemetry/sdk-logs");
const { BasicTracerProvider } = require("@opentelemetry/sdk-trace-base");

const [, , dist, endpoint] = process.argv;
const { structLogRecordProcessor, structSpanProcessor } = require(path.join(dist, "index.js"));
const exporters = require(path.join(dist, "exporters.js"));
const factories = require(path.join(dist, "otel-factories.js"));

const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const heapAfterGc = () => {
  global.gc();
  global.gc();
  return process.memoryUsage().heapUsed;
};
const settlingResource = (n, settleMs) =>
  resourceFromAttributes({
    "service.name": `svc-${n}`,
    "cloud.region": new Promise((resolve) => setTimeout(() => resolve("eu-west-1"), settleMs)),
  });

async function main() {
  exporters.setBatchExportTimeoutForTests(1_000);
  factories.setFlushTimeoutForTests(500);
  const options = { ingestKey: "pk-test", endpoint };
  const spans = structSpanProcessor(options);
  const logRecords = structLogRecordProcessor(options);
  const record = (resource, name, payload) => {
    new BasicTracerProvider({ resource, spanProcessors: [spans] })
      .getTracer("churn")
      .startSpan(name, { attributes: { payload } })
      .end();
    new LoggerProvider({ resource, processors: [logRecords] })
      .getLogger("churn")
      .emit({ body: name, attributes: { payload } });
  };

  let maxQueued = 0;
  let maxHeld = 0;
  const heap = [];
  let n = 0;
  const started = Date.now();
  let nextHeapAt = 2_000;
  let lastFlush = 0;
  while (Date.now() - started < 6_000) {
    const resource = settlingResource(n, 5);
    for (let i = 0; i < 10; i += 1) {
      n += 1;
      record(resource, `churn ${n}`, `${n}:`.padEnd(1_024, "x"));
    }
    if (Date.now() - lastFlush >= 250) {
      lastFlush = Date.now();
      void spans.forceFlush();
      void logRecords.forceFlush();
    }
    maxQueued = Math.max(maxQueued, spans.life.queued, logRecords.life.queued);
    maxHeld = Math.max(maxHeld, spans.pending.held, logRecords.pending.held);
    if (Date.now() - started >= nextHeapAt) {
      heap.push(heapAfterGc());
      nextHeapAt += 2_000;
    }
    await pause(20);
  }
  heap.push(heapAfterGc());

  console.log("end responses");
  for (let i = 0; i < 200 && (spans.life.exportQueue.active > 0 || logRecords.life.exportQueue.active > 0); i += 1) {
    await pause(50);
  }
  // Let any drain still queued finish against the now answering ingest.
  for (let i = 0; i < 200 && (spans.life.queued > 0 || logRecords.life.queued > 0); i += 1) await pause(50);
  const queuedAfterResponses = spans.life.queued + logRecords.life.queued;

  const fresh = settlingResource("fresh", 50);
  for (let i = 0; i < 50; i += 1) record(fresh, `fresh ${i}`, "fresh");
  const flushStarted = Date.now();
  await Promise.all([spans.forceFlush(), logRecords.forceFlush()]);
  const freshFlushMs = Date.now() - flushStarted;

  const shutdownStarted = Date.now();
  await Promise.all([spans.shutdown(), logRecords.shutdown()]);
  const shutdownMs = Date.now() - shutdownStarted;

  console.log(
    JSON.stringify({ records: n, maxQueued, maxHeld, heap, queuedAfterResponses, freshFlushMs, shutdownMs })
  );
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(err);
    process.exit(1);
  }
);
