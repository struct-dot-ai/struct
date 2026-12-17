#!/usr/bin/env node
// `npm run dev`: runs `tshy --watch` and bundles serializers, metric bindings, startup processors and the private tracer
// after every rebuild that rewrote any output (tshy writes unbundled modules,
// without the bundle's banner). Consumers should reload after bundling finishes. tshy replaces the
// `dist/` folders on each build, so a watch on them would go stale: the wrapper checks the eight
// files twice a second instead. tshy runs as a child of this Node process (its JavaScript entry, no
// shell or `npx`) in its own process group, and a stop ends that group, so no `tshy --watch`
// outlives the wrapper. POSIX only (Linux, macOS): on Windows run `npx tshy --watch` and, after
// each rebuild, `node scripts/bundle-otlp-serializers.mjs`.
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

if (process.platform === "win32") {
  console.error(
    "npm run dev is POSIX only. On Windows run `npx tshy --watch` and, after each rebuild, run `node scripts/bundle-otlp-serializers.mjs`."
  );
  process.exit(1);
}

const pkg = join(dirname(fileURLToPath(import.meta.url)), "..");
const run = (args) => spawnSync(process.execPath, args, { cwd: pkg, stdio: "inherit" });

let stopping = false;
let check;
function stop(signal) {
  if (stopping) return;
  stopping = true;
  if (check !== undefined) clearInterval(check);
  if (tshy.exitCode !== null || tshy.signalCode !== null) return;
  try {
    process.kill(-tshy.pid, signal);
  } catch {
    // Already gone.
  }
}

const targets = ["esm", "commonjs"].flatMap((dialect) =>
  ["otlp-serializers.js", "otel-bindings.cjs", "private-trace.cjs", "preload-batches.js"].map((file) => join(pkg, "dist", dialect, file))
);
// The bundle's banner; tshy's unbundled module has none.
const bundled = (file) => {
  try {
    return readFileSync(file, "utf8").startsWith("/*! Copyright The OpenTelemetry Authors");
  } catch {
    return false;
  }
};
// tshy's own JavaScript entry, invoked directly with this Node executable, in its own process group.
const require = createRequire(join(pkg, "package.json"));
const tshyManifest = require.resolve("tshy/package.json");
const tshyBin = JSON.parse(readFileSync(tshyManifest, "utf8")).bin;
const tshyEntry = join(dirname(tshyManifest), typeof tshyBin === "string" ? tshyBin : tshyBin.tshy);
const tshy = spawn(process.execPath, [tshyEntry, "--watch"], { cwd: pkg, stdio: "inherit", detached: true });
for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(signal, () => stop(signal));

check = setInterval(() => {
  if (stopping) return;
  if (targets.every((file) => existsSync(file)) && !targets.every(bundled)) {
    if (run([join(pkg, "scripts", "bundle-otlp-serializers.mjs")]).status !== 0) {
      process.exitCode = 1;
      stop("SIGTERM");
    }
  }
}, 500);

tshy.on("exit", (code) => {
  stop("SIGTERM");
  process.exit(process.exitCode ?? code ?? 0);
});
