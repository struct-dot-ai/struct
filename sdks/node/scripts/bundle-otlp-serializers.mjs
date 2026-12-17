import { readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

const pkg = fileURLToPath(new URL("..", import.meta.url));
const transformer = "@opentelemetry/otlp-transformer";
// dev.mjs detects completed bundles by the exact prefix on this first line.
const otelBanner = `/*! Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 * Modified by Struct to bundle only the OTLP trace and log serializers.
 */`;
// The CommonJS wrapper includes esbuild's export helpers.
const licensePath = createRequire(import.meta.url).resolve("esbuild/LICENSE.md");
const runtimeBanner = `/*! esbuild runtime
${await readFile(licensePath, "utf8")}*/`;

const startupBanner = `/*! Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 * Modified by Struct to unref timeouts in automatic startup processors.
 */`;
const sharedModules = ["api", "api-logs", "core", "resources"].map(pkg => `@opentelemetry/${pkg}`);

for (const [dialect, format] of [["esm", "esm"], ["commonjs", "cjs"]]) {
  const { metafile, outputFiles } = await build({
    absWorkingDir: pkg,
    entryPoints: ["src/otlp-serializers.ts"],
    outfile: `dist/${dialect}/otlp-serializers.js`,
    bundle: true,
    mainFields: ["module", "main"],
    platform: "node",
    target: "node18.19",
    format,
    legalComments: "inline",
    banner: { js: format === "cjs" ? `${otelBanner}\n${runtimeBanner}` : otelBanner },
    metafile: true,
    write: false,
    plugins: [{
      name: "bundle-only-otlp-transformer",
      setup(bundle) {
        bundle.onResolve({ filter: /^[^./]/ }, ({ path, kind }) =>
          kind === "entry-point" || path === transformer ? undefined : { path, external: true }
        );
      },
    }],
  });
  const [output] = Object.values(metafile.outputs);
  if (
    output.imports.some(({ path }) => path !== "@opentelemetry/api" && path !== "@opentelemetry/api-logs") ||
    Object.entries(output.inputs).some(([path, { bytesInOutput }]) => bytesInOutput > 0 && path.includes("/metrics/"))
  ) {
    throw new Error(`The ${dialect} OTLP trace/log serializers must not load another SDK or metrics code`);
  }
  await writeFile(outputFiles[0].path, outputFiles[0].contents);

  const startup = await build({
    absWorkingDir: pkg,
    entryPoints: ["src/preload-batches.ts"],
    outfile: `dist/${dialect}/preload-batches.js`,
    inject: ["scripts/startup-timeouts.mjs"],
    external: sharedModules,
    bundle: true,
    mainFields: ["module", "main"],
    platform: "node",
    target: "node22",
    format,
    minifySyntax: true,
    minifyWhitespace: true,
    legalComments: "inline",
    banner: { js: `${startupBanner}\n${runtimeBanner}` },
    metafile: true,
    write: false,
  });
  const [batch] = Object.values(startup.metafile.outputs);
  if (!batch.inputs["scripts/startup-timeouts.mjs"]?.bytesInOutput ||
      batch.imports.some(({ path }) => !path.startsWith("node:") && !sharedModules.includes(path)) ||
      Object.keys(batch.inputs).some(path => path.includes("node_modules/") &&
        !/\/@opentelemetry\/(sdk-trace(-base)?|sdk-logs|sdk-metrics|semantic-conventions)\//.test(path))) {
    throw new Error(`Unexpected dependency or missing timer binding in ${dialect} startup processors`);
  }
  await writeFile(startup.outputFiles[0].path, startup.outputFiles[0].contents);
}

// Keep the synchronous, lazy require() boundary in otel-bindings.cjs. A named
// re-export lets esbuild drop the other signals and HTTP exporter, which would
// otherwise load their own copies of the metrics SDK during Node startup.
const metricExports = new Map([
  [transformer, "ProtobufMetricsSerializer"],
  ["@opentelemetry/exporter-metrics-otlp-http", "OTLPMetricExporterBase, AggregationTemporalityPreference"],
]);
const metricsBanner = `/*! Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 * Modified by Struct to bundle the OTLP metric serializer and exporter base.
 */`;
const metrics = await build({
  absWorkingDir: pkg,
  entryPoints: ["src/otel-bindings.cjs"],
  bundle: true,
  mainFields: ["module", "main"],
  platform: "node",
  target: "node18.19",
  format: "cjs",
  legalComments: "inline",
  banner: { js: `${metricsBanner}\n${runtimeBanner}` },
  metafile: true,
  write: false,
  plugins: [{
    name: "bundle-otlp-metrics",
    setup(bundle) {
      bundle.onResolve({ filter: /^[^./]/ }, ({ path, kind }) => {
        if (kind === "entry-point") return;
        if (!metricExports.has(path)) return { path, external: true };
        if (kind === "require-call") return { path, namespace: "metric-exports" };
      });
      bundle.onLoad({ filter: /.*/, namespace: "metric-exports" }, ({ path }) => ({
        resolveDir: pkg,
        contents: `export { ${metricExports.get(path)} } from "${path}";`,
      }));
    },
  }],
});
const [bindings] = Object.values(metrics.metafile.outputs);
const shared = new Set(["api", "core", "sdk-metrics", "otlp-exporter-base", "otlp-exporter-base/node-http"]
  .map((name) => "@opentelemetry/" + name));
if (bindings.imports.some(({ path }) => !shared.has(path)) ||
    Object.entries(bindings.inputs).some(([path, { bytesInOutput }]) =>
      bytesInOutput > 0 && /\/(logs|trace|json)\//.test(path))) {
  throw new Error("Unexpected dependency in OTLP metric bindings");
}
for (const dialect of ["esm", "commonjs"]) {
  await writeFile(new URL(`../dist/${dialect}/otel-bindings.cjs`, import.meta.url), metrics.outputFiles[0].contents);
}

const traceBanner = `/*! Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 * Modified by Struct to isolate the private trace provider from module load hooks.
 */`;
const privateTrace = await build({
  absWorkingDir: pkg,
  entryPoints: ["src/private-trace.cjs"],
  bundle: true,
  mainFields: ["module", "main"],
  platform: "node",
  target: "node18.19",
  format: "cjs",
  legalComments: "inline",
  banner: { js: `${traceBanner}\n${runtimeBanner}` },
  external: ["@opentelemetry/api", "@opentelemetry/core", "@opentelemetry/resources", "@opentelemetry/context-async-hooks"],
  metafile: true,
  write: false,
});
const [traceOutput] = Object.values(privateTrace.metafile.outputs);
if (!traceOutput.imports.some(({ path }) => path === "@opentelemetry/api") ||
    traceOutput.imports.some(({ path }) => path.startsWith("@opentelemetry/sdk-trace"))) {
  throw new Error("Private tracing must share the OpenTelemetry API but not the trace provider");
}
for (const dialect of ["esm", "commonjs"]) {
  await writeFile(new URL(`../dist/${dialect}/private-trace.cjs`, import.meta.url), privateTrace.outputFiles[0].contents);
}
