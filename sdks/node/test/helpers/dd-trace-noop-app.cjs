/**
 * The app for the "requests in dd-trace's no-op store" test in
 * test/otel-vendors/dd-trace-agent-requests.test.ts. dd-trace and Struct's plain Node preload are
 * loaded by the test's preload flags. Under an OpenTelemetry parent span with baggage, it sends
 * node:http and fetch GETs to `IGNORED_URL` inside dd-trace's no-op store (and from a timer started
 * there), the same to `ORDINARY_URL` at the same time outside it, then again under an ordinary
 * dd-trace request span, and prints each answer.
 */
const http = require("node:http");
const { createRequire } = require("node:module");
const path = require("node:path");

const sdkRequire = createRequire(path.join(process.env.STRUCT_SDK_DIR, "package.json"));
const ddRequire = createRequire(path.join(process.env.DD_TRACE_DIR, "package.json"));
const { context, propagation, trace } = sdkRequire("@opentelemetry/api");
const tracer = ddRequire("dd-trace");
const legacy = ddRequire("dd-trace/packages/datadog-core").storage("legacy");
const ignored = process.env.IGNORED_URL;
const ordinary = process.env.ORDINARY_URL;

function get(url, tag) {
  return new Promise((resolve, reject) => {
    http
      .get(url, { agent: false, headers: { "x-app": tag } }, (res) => {
        let body = "";
        res.on("data", (chunk) => (body += chunk));
        res.on("end", () => resolve([res.statusCode, body]));
      })
      .on("error", reject);
  });
}

async function fetchText(url, tag) {
  const res = await fetch(url, { headers: { "x-app": tag } });
  return [res.status, await res.text()];
}

function both(base, name) {
  return Promise.all([get(`${base}/${name}-http`, `${name}-http`), fetchText(`${base}/${name}-fetch`, `${name}-fetch`)]);
}

async function main() {
  const results = {};
  const otel = trace.getTracer("app");
  const baggage = propagation.createBaggage({ checkout: { value: "1" } });
  await context.with(propagation.setBaggage(context.active(), baggage), () =>
    otel.startActiveSpan("parent", async (span) => {
      const inStore = legacy.run({ noop: true }, () =>
        Promise.all([both(ignored, "noop"), new Promise((resolve) => setTimeout(() => resolve(both(ignored, "noop-timer")), 5))])
      );
      const alongside = both(ordinary, "alongside");
      results.noop = await inStore;
      results.alongside = await alongside;
      results.after = await tracer.trace("web.request", () => both(ordinary, "after"));
      results.parent = span.spanContext().spanId;
      span.end();
    })
  );
  const provider = trace.getTracerProvider();
  const delegate = typeof provider.getDelegate === "function" ? provider.getDelegate() : provider;
  await delegate.forceFlush?.();
  console.log(JSON.stringify(results));
}

main().then(
  () => process.exit(0),
  (error) => {
    console.error(error);
    process.exit(1);
  }
);
