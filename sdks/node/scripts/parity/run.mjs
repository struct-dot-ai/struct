#!/usr/bin/env node
/**
 * run.mjs — cross-language parity harness orchestrator.
 *
 * Runs each topology pair in TOPOLOGIES through both SDKs, normalizes the
 * emitted spans identically on both sides, and deep-compares them
 * (compare.mjs): the scripted LangChain callback topology through both
 * `StructCallbackHandler`s, and a Vercel AI SDK agent turn (TS) against the
 * same turn through the Python provider patches, on the contract keys.
 *
 * Skips gracefully (exit 0) when `uv` is not on PATH, or when the Python
 * package it needs (`../python`) isn't runnable — this harness is
 * a nice-to-have cross-check, not a hard CI dependency on a `uv` toolchain
 * being present in every environment `npm test` runs in. CI passes --strict
 * to require a positive, nonempty comparison for every topology.
 */
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const strict = process.argv.includes("--strict");
const __dirname = path.dirname(fileURLToPath(import.meta.url));
const packageRoot = path.resolve(__dirname, "../..");
const pythonProjectDir = path.resolve(packageRoot, "../python");

function hasUv() {
  const result = spawnSync("uv", ["--version"], { stdio: "ignore" });
  return result.status === 0;
}

function skip(message) {
  console.log(`SKIP test:parity — ${message}`);
  process.exit(strict ? 1 : 0);
}

function run(cmd, args, options = {}) {
  return spawnSync(cmd, args, {
    cwd: packageRoot,
    encoding: "utf8",
    ...options,
  });
}

function main() {
  if (!hasUv()) {
    skip("`uv` is not on PATH — install uv to run the cross-language parity check.");
  }
  if (!existsSync(pythonProjectDir)) {
    skip(`struct-sdk-python not found at ${pythonProjectDir}.`);
  }

  const tmpDir = mkdtempSync(path.join(tmpdir(), "struct-parity-"));
  try {
    for (const [tsScript, pyScript] of TOPOLOGIES) {
      const status = runPair(tmpDir, tsScript, pyScript);
      if (status !== 0) {
        process.exitCode = status;
        return;
      }
    }
    process.exitCode = 0;
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

/** Each pair drives one logical topology through both SDKs. */
const TOPOLOGIES = [
  // LangChain callback handler on both sides.
  ["scripts/parity/topology.ts", "scripts/parity/topology.py"],
  // Vercel AI SDK (TS) against the Python provider patches, on contract keys.
  ["scripts/parity/topology-vercel-ai.ts", "scripts/parity/topology_vercel_ai.py"],
];

/** Run one TS/Python pair and compare; returns the exit status (0 = parity or skip). */
function runPair(tmpDir, tsScript, pyScript) {
  const name = path.basename(tsScript, ".ts");
  const tsOutPath = path.join(tmpDir, `${name}.ts.json`);
  const pyOutPath = path.join(tmpDir, `${name}.py.json`);

  console.log(`Running TS topology (tsx ${tsScript})...`);
  const tsResult = run("npm", ["exec", "tsx", tsScript]);
  if (tsResult.error || tsResult.status !== 0) {
    console.error("TS topology script failed:");
    console.error(tsResult.stdout);
    console.error(tsResult.stderr);
    return 1;
  }
  writeFileSync(tsOutPath, tsResult.stdout);

  console.log(
    `Running Python topology (uv run --project ${path.relative(packageRoot, pythonProjectDir)} python ${pyScript})...`
  );
  const pyResult = run("uv", ["run", "--project", pythonProjectDir, "python", pyScript]);
  if (pyResult.error) {
    console.log(`SKIP test:parity — could not launch Python topology script (${pyResult.error.message}).`);
    return strict ? 1 : 0;
  }
  if (pyResult.status !== 0) {
    console.error("Python topology script failed:");
    console.error(pyResult.stdout);
    console.error(pyResult.stderr);
    return 1;
  }
  writeFileSync(pyOutPath, pyResult.stdout);

  console.log("Comparing normalized span shapes...");
  const compareResult = run("node", [path.join(__dirname, "compare.mjs"), tsOutPath, pyOutPath]);
  if (compareResult.error) {
    console.error(compareResult.error);
    return 1;
  }
  process.stdout.write(compareResult.stdout);
  process.stderr.write(compareResult.stderr);
  if (strict && compareResult.status === 0 && !/^PASS: .*\([1-9]\d* records\)\.$/m.test(compareResult.stdout)) {
    console.error(`${name} produced no passing comparison with spans.`);
    return 1;
  }
  return compareResult.status ?? 1;
}

main();
