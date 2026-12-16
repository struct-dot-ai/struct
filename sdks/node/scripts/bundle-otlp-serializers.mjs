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
}
