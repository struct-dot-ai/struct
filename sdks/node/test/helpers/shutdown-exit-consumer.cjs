"use strict";
/**
 * Child process for `test/cjs-consumer.test.ts`: an app on the SDK's built CommonJS entry with all
 * three factories. It records a span, a log record and a counter, shuts the three down with the
 * budget at 500 ms, and prints "shutdown started", "shutdown returned" and one JSON line with
 * the sockets left. It never calls `process.exit()`: it must end by itself. Mode "open": ingest
 * keeps its responses open. Mode "retry": the resource settles 400 ms into shutdown (the app's
 * one timer, gone by then) and ingest answers 503 with `Retry-After: 9`. Modes "setup-late" and
 * "setup-early": each exporter's HTTP transport waits to create its agent until the app
 * releases it, right after shutdown returned or 100 ms into shutdown.
 * Usage: node shutdown-exit-consumer.cjs <sdk commonjs dir> <ingest endpoint> <mode>
 */
const path = require("node:path");
const { LoggerProvider } = require("@opentelemetry/sdk-logs");
const { MeterProvider } = require("@opentelemetry/sdk-metrics");
const { resourceFromAttributes } = require("@opentelemetry/resources");
const { BasicTracerProvider } = require("@opentelemetry/sdk-trace-base");

const [, , dist, endpoint, mode] = process.argv;
const { structLogRecordProcessor, structMetricReader, structSpanProcessor } = require(path.join(dist, "index.js"));
const factories = require(path.join(dist, "otel-factories.js"));
const exporters = require(path.join(dist, "exporters.js"));

// stdout and the server's HTTP sockets are independent. Observe the sender's
// own shutdown boundary even if the parent processes the last body later.
let requestsStarted = 0;
let flushed = 0;
let returned = false;
require("node:diagnostics_channel").subscribe("http.client.request.start", ({ request }) => {
  requestsStarted++;
  if (returned) {
    console.error("HTTP request started after shutdown");
    process.exitCode = 1;
  }
  request.once("finish", () => { flushed++; });
});

const nextTurn = () => new Promise((resolve) => setImmediate(resolve));

async function main() {
  factories.setFlushTimeoutForTests(500);
  let releaseSetup = () => undefined;
  if (mode.startsWith("setup-")) {
    exporters.holdAgentSetupForTests(
      new Promise((resolve) => {
        releaseSetup = resolve;
      })
    );
  }
  const options = { ingestKey: "pk-test", endpoint };
  let settle = () => undefined;
  const resource =
    mode === "retry"
      ? resourceFromAttributes({
          "service.name": "checkout-api",
          "cloud.region": new Promise((resolve) => {
            settle = () => resolve("eu-west-1");
          }),
        })
      : undefined;
  const tracerProvider = new BasicTracerProvider({ resource, spanProcessors: [structSpanProcessor(options)] });
  const loggerProvider = new LoggerProvider({ resource, processors: [structLogRecordProcessor(options)] });
  const meterProvider = new MeterProvider({ resource, readers: [structMetricReader(options)] });
  tracerProvider.getTracer("exit").startSpan("checkout").end();
  loggerProvider.getLogger("exit").emit({ body: "order placed" });
  meterProvider.getMeter("exit").createCounter("orders").add(1);

  console.log("shutdown started");
  if (mode === "retry") setTimeout(settle, 400);
  if (mode === "setup-early") setTimeout(releaseSetup, 100);
  const started = performance.now();
  const took = (p) => p.then(() => Math.round(performance.now() - started));
  const shutdownMs = await Promise.all([took(tracerProvider.shutdown()), took(loggerProvider.shutdown()), took(meterProvider.shutdown())]);
  returned = true;
  const atShutdown = { started: requestsStarted, flushed };
  console.log("shutdown returned");
  releaseSetup();
  // Destroyed sockets close on a later turn.
  await nextTurn();
  await nextTurn();
  const sockets = process.getActiveResourcesInfo().filter((kind) => kind.includes("TCP"));
  console.log(JSON.stringify({ sockets, shutdownMs, atShutdown }));
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
