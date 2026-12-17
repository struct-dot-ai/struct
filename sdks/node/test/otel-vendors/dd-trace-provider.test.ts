import { execFile } from "node:child_process";
import { createRequire } from "node:module";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";
import { supportsSyncHooks } from "import-in-the-middle/register-hooks.mjs";
import { afterEach, beforeAll, beforeEach, describe, expect, it } from "vitest";

import { fixtureRequire, nodeAtLeast, structSpans } from "../helpers/otel-host.js";
import { OtlpSink } from "../helpers/otlp-sink.js";

const run = promisify(execFile);
const cwd = fileURLToPath(new URL("../..", import.meta.url));
const vendor = createRequire(new URL("../fixtures/dd-trace-6.27.0/package.json", import.meta.url));
const { decode } = fixtureRequire("otel-vendors")("@msgpack/msgpack");

describe.skipIf(!nodeAtLeast(22))("dd-trace provider replacement", () => {
  let ingest: OtlpSink;
  let agent: OtlpSink;

  beforeAll(async () => {
    await run("npm", ["run", "build"], { cwd });
  }, 120_000);

  beforeEach(async () => {
    ingest = await OtlpSink.start();
    agent = await OtlpSink.start();
  });

  afterEach(async () => {
    await Promise.all([ingest.close(), agent.close()]);
  });

  for (const esm of [false, true]) {
    const flag = esm ? "--import" : "--require";
    const init = esm ? pathToFileURL(vendor.resolve("dd-trace/initialize.mjs")).href : vendor.resolve("dd-trace/init");
    for (const setting of ["DD_TRACE_OTEL_ENABLED", "OTEL_SDK_DISABLED"]) {
      function launch(script: string, extra: string[] = []) {
        return run(process.execPath, [flag, init, ...extra, "-e", script], {
          cwd,
          timeout: 15_000,
          env: {
            [setting]: setting === "DD_TRACE_OTEL_ENABLED" ? "true" : "false",
            STRUCT_INGEST_KEY: "synthetic",
            STRUCT_INGEST_URL: ingest.endpoint,
            DD_TRACE_AGENT_URL: agent.endpoint,
            DD_REMOTE_CONFIGURATION_ENABLED: "false",
            DD_INSTRUMENTATION_TELEMETRY_ENABLED: "false",
            DD_TRACE_STARTUP_LOGS: "false",
            DD_RUNTIME_METRICS_ENABLED: "false",
          },
        });
      }

      it(`${flag} with ${setting} keeps private and app-supplied tracers separate`, async () => {
        await launch(`
          const assert = require("node:assert/strict");
          const dd = require(${JSON.stringify(vendor.resolve("dd-trace"))});
          (async () => {
            const { StructSDK } = ${esm ? 'await import("@struct-ai/sdk")' : 'require("@struct-ai/sdk")'};
            const app = new dd.TracerProvider();
            for (const [name, tracerProvider] of [["checkout", undefined], ["inventory", app]]) {
              const sdk = new StructSDK();
              sdk.init({ ingestKey: "synthetic", endpoint: process.env.STRUCT_INGEST_URL, observations: false, tracerProvider });
              await sdk.ready;
              assert.equal(await sdk.agent({ name }, async () => 42), 42);
              await sdk.shutdown();
            }
            await app.forceFlush();
          })().catch(error => { console.error(error); process.exitCode = 1; });
        `);
        const names = agent.to("/v0.4/traces").flatMap(({ body }) => {
          const traces = decode(body, { useBigInt64: true }) as { name: string }[][];
          return traces.flat().map(span => span.name);
        });
        expect(names.filter(name => name.startsWith("invoke_agent"))).toEqual(["invoke_agent inventory"]);
        expect(structSpans(ingest).map(span => span.name)).toEqual(["invoke_agent checkout"]);
      });

      it.skipIf(!supportsSyncHooks())(`${flag} with ${setting} contains incompatible spans after startup`, async () => {
        const { stderr } = await launch(`
          const tracer = require("@opentelemetry/api").trace.getTracer("checkout");
          tracer.startSpan("first").end();
          tracer.startSpan("second").end();
        `, [flag, "@struct-ai/sdk/register"]);
        expect(stderr.match(/suppressed exception at Node startup span end/g)).toHaveLength(1);
        expect(structSpans(ingest)).toEqual([]);
      });
    }
  }
});
