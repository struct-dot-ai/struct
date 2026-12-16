"use strict";
/**
 * Child process for `test/cjs-consumer.test.ts`: an app on the SDK's built CommonJS entry that
 * keeps one resource whose async attribute never settles, and for 30 rounds creates span and log
 * processors and providers on it, records 5 spans and log records (1 KB attribute each), shuts
 * them down (budget 100 ms) and drops them, counting processor lifecycles (each holding its batch
 * processor and exporter) collected after GC and sampling
 * the heap. As a control, 5 processors on a second pending resource are shut down while a sixth
 * stays live; that resource then settles and the live one flushes. Prints one JSON line.
 * Usage: node --expose-gc closed-owner-consumer.cjs <sdk commonjs dir> <ingest endpoint>
 */
const path = require("node:path");
const { resourceFromAttributes } = require("@opentelemetry/resources");
const { LoggerProvider } = require("@opentelemetry/sdk-logs");
const { BasicTracerProvider } = require("@opentelemetry/sdk-trace-base");

const [, , dist, endpoint] = process.argv;
const { structLogRecordProcessor, structSpanProcessor } = require(path.join(dist, "index.js"));
const factories = require(path.join(dist, "otel-factories.js"));

const nextTurn = () => new Promise((resolve) => setImmediate(resolve));
const collectGarbage = async () => {
  for (let i = 0; i < 3; i += 1) {
    global.gc();
    await nextTurn();
  }
};

async function main() {
  // The SDK's deadlines don't hold the process open; this app keeps running until it is done.
  const keepAlive = setInterval(() => undefined, 1_000);
  factories.setFlushTimeoutForTests(100);
  const options = { ingestKey: "pk-test", endpoint };
  // The host keeps this resource, and its pending attribute, for the whole run.
  const neverSettles = resourceFromAttributes({ "service.name": "stuck", "cloud.region": new Promise(() => undefined) });

  let created = 0;
  let collected = 0;
  const registry = new FinalizationRegistry(() => {
    collected += 1;
  });
  const heap = [];
  const round = async (resource, live) => {
    const spans = structSpanProcessor(options);
    const logRecords = structLogRecordProcessor(options);
    const tracer = new BasicTracerProvider({ resource, spanProcessors: [spans] }).getTracer("owner");
    const logger = new LoggerProvider({ resource, processors: [logRecords] }).getLogger("owner");
    for (let i = 0; i < 5; i += 1) {
      const payload = `${created}:${i}:`.padEnd(1_024, "x");
      tracer.startSpan(`closed ${created}`, { attributes: { payload } }).end();
      logger.emit({ body: `closed ${created}`, attributes: { payload } });
    }
    created += 2;
    if (live) return { spans, logRecords };
    await Promise.all([spans.shutdown(), logRecords.shutdown()]);
    // The lifecycle holds the batch processor and exporter: what a retained observer would keep.
    registry.register(spans.life, "span");
    registry.register(logRecords.life, "log");
    return undefined;
  };
  for (let r = 1; r <= 30; r += 1) {
    await round(neverSettles, false);
    if (r % 10 === 0) {
      await collectGarbage();
      heap.push(process.memoryUsage().heapUsed);
    }
  }
  await collectGarbage();
  const closedCollected = collected;
  const closedCreated = created;

  // Control: closed owners and one live owner on a resource that settles.
  let settle;
  const settles = resourceFromAttributes({
    "service.name": "control",
    "cloud.region": new Promise((resolve) => {
      settle = () => resolve("eu-west-1");
    }),
  });
  for (let i = 0; i < 5; i += 1) await round(settles, false);
  const live = await round(settles, true);
  const liveTracer = new BasicTracerProvider({ resource: settles, spanProcessors: [live.spans] }).getTracer("live");
  liveTracer.startSpan("live span").end();
  new LoggerProvider({ resource: settles, processors: [live.logRecords] }).getLogger("live").emit({ body: "live record" });
  settle();
  factories.setFlushTimeoutForTests(2_000);
  await Promise.all([live.spans.forceFlush(), live.logRecords.forceFlush()]);
  await Promise.all([live.spans.shutdown(), live.logRecords.shutdown()]);

  clearInterval(keepAlive);
  console.log(JSON.stringify({ closedCreated, closedCollected, heap }));
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(err);
    process.exit(1);
  }
);
