// The app never initializes the SDK or flushes a pipeline. Closing the listener
// and its IPC channel leaves the final request to the preload's natural drain.
export function appSource(ext) {
  const imports = ext === 'cjs' ? `
    "use strict";
    const { createServer } = require("node:http");
    const { metrics, trace } = require("@opentelemetry/api");
    const { logs } = require("@opentelemetry/api-logs");
    const { struct } = require("@struct-ai/sdk");
  ` : `
    import { createServer } from "node:http";
    import { metrics, trace } from "@opentelemetry/api";
    import { logs } from "@opentelemetry/api-logs";
    import { struct } from "@struct-ai/sdk";
  `;
  return `${imports}
    function ready() { return 1; }
    function checkout(marker) { return marker; }
    process.once("beforeExit", () => console.log("beforeExit", Date.now()));
    const server = createServer((req, res) => {
      const [, stage, marker] = req.url.split("/");
      if (stage === "initial") ready();
      const output = checkout(marker);
      if (stage === "last") {
        struct.getTracer().startSpan("sdk." + marker).end();
        struct.getLogger().emit({ body: "sdk." + marker });
        trace.getTracer("app").startSpan("app." + marker).end();
        logs.getLogger("app").emit({ body: "app." + marker });
        metrics.getMeter("app").createCounter("checkout.items").add(17);
      }
      res.end(output);
      if (stage === "last") server.close(() => process.disconnect());
    });
    server.listen(0, "127.0.0.1", () => process.send(server.address().port));
  `;
}

export function definitions(ext) {
  const target = (symbol) => ({ module: "checkout-demo/app." + ext, symbol });
  return [
    {
      observation: "obs_ready",
      definition: {
        target: target("ready"), at: { event: "return" },
        capture: { value: { read: "result", type: "int" } },
        emit: { event: { name: "checkout.ready", attributes: { ready: { field: "value" } } } },
      },
    },
    {
      observation: "obs_checkout",
      definition: {
        target: target("checkout"), at: { event: "return" },
        capture: { value: { read: "args['marker']", type: "string" } },
        emit: { event: { name: "checkout.return", attributes: { marker: { field: "value" } } } },
      },
    },
    {
      observation: "obs_count",
      definition: {
        target: target("checkout"), at: { event: "return" }, capture: {},
        emit: { metrics: [{ type: "counter", name: "checkout.calls", unit: "{call}", value: 1, attributes: {} }] },
      },
    },
  ];
}
