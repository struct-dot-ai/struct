/**
 * The app for test/otel-vendors/dd-trace-own-requests.test.ts, run under dd-trace and Struct's
 * plain Node preload in either order (the test sets the `-r` flags). Ports come from the test, so
 * every run's Datadog spans can be compared span for span. With STRUCT_LOADED=1 it also flushes
 * Struct's pipeline inside a request and sends the Observations runtime's requests.
 */
const http = require("node:http");
const { createRequire } = require("node:module");
const path = require("node:path");

const sdkDir = process.env.STRUCT_SDK_DIR;
const struct = process.env.STRUCT_LOADED === "1";
const sdkRequire = createRequire(path.join(sdkDir, "package.json"));
const { metrics, trace } = sdkRequire("@opentelemetry/api");
const { logs } = sdkRequire("@opentelemetry/api-logs");
const downstream = `http://127.0.0.1:${process.env.DOWNSTREAM_PORT}`;
const ingest = `http://127.0.0.1:${process.env.STRUCT_PORT}`;

function get(url) {
  return new Promise((resolve, reject) => {
    http
      .get(url, { agent: false }, (res) => {
        res.resume();
        res.on("end", resolve);
      })
      .on("error", reject);
  });
}

/** Struct's pipeline flushed the way an app flushes its OpenTelemetry providers. */
function flushStruct() {
  const tracer = trace.getTracerProvider();
  const delegate = typeof tracer.getDelegate === "function" ? tracer.getDelegate() : tracer;
  const logger = logs.getLoggerProvider();
  return Promise.all([delegate.forceFlush?.(), logger.forceFlush?.()]);
}

process.on("unhandledRejection", (error) => {
  console.error("unhandled rejection", error);
  process.exitCode = 1;
});

const routes = {
  async "/work"() {
    await get(`${downstream}/legacy`);
    await (await fetch(`${downstream}/fetch`)).text();
    logs.getLogger("app").emit({ body: "work done" });
  },
  // The flush starts inside the request and isn't awaited: the request's own call stays traced.
  async "/flush"() {
    if (struct) void flushStruct();
    await get(`${downstream}/after-flush`);
  },
  async "/flush-await"() {
    if (struct) await flushStruct();
    await get(`${downstream}/after-flush-await`);
  },
  // Spans, log records and metrics flushed together while the request's own downstream call runs.
  async "/flush-retry"() {
    logs.getLogger("app").emit({ body: "before retried flush" });
    metrics.getMeter("app").createCounter("app.flushes").add(1);
    const flushed = struct ? Promise.all([flushStruct(), metrics.getMeterProvider().forceFlush?.()]) : undefined;
    await Promise.all([flushed, get(`${downstream}/during-flush-retry`)]);
    await get(`${downstream}/after-flush-retry`);
  },
  // The Observations runtime's transport, as its configuration, descriptor and delivery requests use it.
  async "/observations"() {
    if (struct) {
      const { nodeHttp } = require(path.join(sdkDir, "dist/commonjs/observations/runtime/http.js"));
      const send = (method, route, body) =>
        nodeHttp({ method, url: `${ingest}${route}`, headers: { "x-struct-api-key": "test" }, body, timeoutMs: 2_000, maxBytes: 10_000 });
      await send("GET", "/v1/observations/config");
      await send("GET", "/v1/observations/descriptors/test");
      await send("POST", "/v1/observations/batches", Buffer.from("batch"));
    }
    await get(`${downstream}/after-observations`);
  },
};

const server = http.createServer((req, res) => {
  if (req.url === "/exit") {
    res.end("bye");
    server.close();
    server.closeAllConnections?.();
    return;
  }
  routes[req.url]().then(
    () => res.end("done"),
    (error) => {
      res.statusCode = 500;
      res.end(String(error));
    }
  );
});
server.listen(Number(process.env.APP_PORT), "127.0.0.1", () => console.log("ready"));
