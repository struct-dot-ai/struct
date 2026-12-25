// From sdks/node after npm ci, on Linux or macOS:
// node --experimental-transform-types scripts/dev-smoke.mjs
import assert from "node:assert/strict";
import { execFile, execFileSync, spawn } from "node:child_process";
import { appendFileSync, cpSync, existsSync, mkdtempSync, readFileSync, readdirSync,
  rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { OtlpSink, decodeMetrics, itemsOf } from "../test/helpers/otlp-sink.ts";

const sdk = fileURLToPath(new URL("..", import.meta.url));
const cwd = mkdtempSync(join(tmpdir(), "sdk-watch-"));
const file = (...parts) => join(cwd, ...parts);
function read(name) {
  try {
    return readFileSync(file(name), "utf8");
  } catch (error) {
    // tshy can replace either output directory while the probe is reading it.
    if (error.code !== "ENOENT") throw error;
    return "";
  }
}
const run = promisify(execFile);
const formats = ["esm", "commonjs"];

async function until(condition, label, timeout = 120_000) {
  const deadline = Date.now() + timeout;
  while (!condition()) {
    if (Date.now() >= deadline) throw new Error("Timed out waiting for " + label);
    await wait(100);
  }
}

async function verify(stage, edits) {
  const bundled = () => formats.every((format) =>
    ["otlp-serializers.js", "otel-bindings.cjs", "private-trace.cjs", "preload-batches.js"].every((name) => {
      const code = read("dist/" + format + "/" + name);
      return code.startsWith("/*! Copyright The OpenTelemetry Authors") && code.includes(edits[name] ?? "");
    }));
  await until(bundled, stage + " bundles");
  const sink = await OtlpSink.start();
  try {
    for (const format of formats) {
      const trace = read("dist/" + format + "/private-trace.cjs");
      assert.match(trace, /require\("@opentelemetry\/api"\)/);
      assert.doesNotMatch(trace, /require\("@opentelemetry\/sdk-trace/);
      const before = sink.to("/v1/metrics").length;
      const flags = format === "esm" ? ["--import", "--input-type=module"] : ["--require", "--input-type=commonjs"];
      const source = format === "esm"
        ? 'import { metrics } from "@opentelemetry/api";'
        : 'const { metrics } = require("@opentelemetry/api");';
      await run(process.execPath, [flags[0], "@struct-ai/sdk/register", flags[1], "-e", source + `
        const meter = metrics.getMeter("watch");
        meter.createCounter("watch.calls").add(7);
        meter.createHistogram("watch.size").record(31);
        meter.createUpDownCounter("watch.active").add(-2);
      `], { cwd, timeout: 15_000, env: { STRUCT_INGEST_KEY: "synthetic", STRUCT_INGEST_URL: sink.endpoint } });
      const metrics = sink.to("/v1/metrics").slice(before)
        .flatMap(({ body }) => itemsOf(decodeMetrics(body)))
        .filter(({ name }) => name.startsWith("watch."))
        .sort((a, b) => a.name.localeCompare(b.name));
      assert.deepEqual(metrics, [
        { name: "watch.active", kind: "sum", temporality: 2, values: [-2] },
        { name: "watch.calls", kind: "sum", temporality: 1, values: [7] },
        { name: "watch.size", kind: "histogram", temporality: 1, values: [1] },
      ]);
      console.log(stage, format, "bundled and decoded", metrics);
    }
  } finally {
    await sink.close();
  }
}

function running(pid) {
  try {
    return process.kill(pid, 0);
  } catch (error) {
    if (error.code !== "ESRCH") throw error;
    return false;
  }
}

// In a container PID 1 may leave exited compilers unreaped. kill(-pgid, 0)
// alone counts these zombies as running even though they cannot execute.
function liveGroup(...groups) {
  const table = execFileSync("ps", ["-A", "-o", "pgid=,stat="], { encoding: "utf8" });
  return table.trim().split("\n").some((line) => {
    const [group, state] = line.trim().split(/\s+/);
    return Number(group) > 0 && groups.includes(Number(group)) && !state.startsWith("Z");
  });
}

function snapshot() {
  return readdirSync(file("dist"), { recursive: true }).sort().map((path) =>
    [path, statSync(file("dist", path)).mtimeMs]);
}

let safeToRemove = true;

async function watch(fail) {
  // The fixture processes signal themselves. Recorded PIDs are for liveness checks only.
  const record = file("record.cjs");
  writeFileSync(record, `
    const main = process.argv[1] ?? "";
    const fs = require("node:fs");
    // Every Node descendant, including the detached compiler watcher, observes
    // this fixture-specific abort even if its parent has already exited.
    setInterval(() => {
      if (fs.existsSync(__dirname + "/abort")) process.exit(1);
    }, 100).unref();
    if (main.endsWith("/scripts/dev.mjs")) {
      fs.writeFileSync(__dirname + "/wrapper", String(process.pid));
      const stop = setInterval(() => {
        if (!fs.existsSync(__dirname + "/stop")) return;
        clearInterval(stop);
        process.kill(process.pid, "SIGTERM");
      }, 25);
      stop.unref();
    }
    if (process.argv.includes("--watch")) fs.writeFileSync(__dirname + "/watcher", String(process.pid));
    if (main.endsWith("/typescript/bin/tsc")) fs.appendFileSync(__dirname + "/compiler", process.pid + "\\n");
  `);
  for (const name of ["wrapper", "watcher", "compiler", "stop", "abort"]) rmSync(file(name), { force: true });
  const child = spawn("npm", ["run", "dev"], {
    cwd, stdio: "inherit", detached: true,
    env: { ...process.env, NODE_OPTIONS: "--require=" + JSON.stringify(record) },
  });
  const watcher = () => Number(read("watcher"));
  const wrapper = () => Number(read("wrapper"));
  const stopped = () => (child.exitCode !== null || child.signalCode !== null)
    && !liveGroup(child.pid, watcher());
  try {
    await until(() => watcher() && wrapper(), "watcher startup", 15_000);
    if (!fail) {
      const edits = {};
      await verify("clean", edits);
      edits["preload-batches.js"] = "startup-edit";
      appendFileSync(file("src/preload-batches.ts"), "\n/*! startup-edit */\n");
      await verify("startup edit", edits);
      edits["otlp-serializers.js"] = "serializer-edit";
      appendFileSync(file("src/otlp-serializers.ts"), "\n/*! serializer-edit */\n");
      await verify("serializer edit", edits);
      edits["otel-bindings.cjs"] = "bindings-edit";
      appendFileSync(file("src/otel-bindings.cjs"), "\n/*! bindings-edit */\n");
      await verify("bindings edit", edits);
      edits["private-trace.cjs"] = "provider-edit";
      appendFileSync(file("src/private-trace.cjs"), "\n/*! provider-edit */\n");
      await verify("private provider edit", edits);

      const before = read("compiler");
      appendFileSync(file("src/otlp-serializers.ts"), "\n/*! rebuilding */\n");
      await until(() => read("compiler") !== before, "compiler during rebuild", 15_000);
      assert.ok(running(Number(read("compiler").trim().split("\n").at(-1))), "compiler already exited");
      writeFileSync(file("stop"), "");
    }
    await until(() => child.exitCode !== null || child.signalCode !== null, "npm exit", 15_000);
    if (fail) {
      assert.equal(read("failure"), "invoked");
    }
    assert.equal(child.exitCode, fail ? 1 : 0);
    await until(() => !running(wrapper()) && !running(watcher()) && !liveGroup(child.pid, watcher()),
      "wrapper and watcher process groups to exit", 5000);
    const state = snapshot();
    appendFileSync(file("src/otel-bindings.cjs"), "\n/*! after stop */\n");
    await wait(1200);
    assert.deepEqual(snapshot(), state);
    console.log(fail ? "bundler failure" : "stop during rebuild", "exit", child.exitCode, "no survivors or writes");
  } catch (error) {
    writeFileSync(file("stop"), "");
    try {
      await until(stopped, "wrapper cleanup", 5000);
    } catch {
      writeFileSync(file("abort"), "");
      try {
        await until(stopped, "fixture process cleanup", 15_000);
      } catch (cleanup) {
        safeToRemove = false;
        throw new AggregateError([error, cleanup], "Retained active fixture at " + cwd);
      }
    }
    throw error;
  }
}

try {
  for (const path of ["src", "package.json", "tsconfig.json", "scripts/dev.mjs", "scripts/bundle-otlp-serializers.mjs", "scripts/startup-timeouts.mjs"]) {
    cpSync(join(sdk, path), file(path), { recursive: true });
  }
  symlinkSync(join(sdk, "node_modules"), file("node_modules"), "dir");
  assert.ok(!existsSync(file("dist")));
  await watch(false);
  // Only a metric output loses its banner. A wrapper checking just serializers would miss it.
  writeFileSync(file("scripts/bundle-otlp-serializers.mjs"),
    'import { writeFileSync } from "node:fs"; writeFileSync("failure", "invoked"); process.exit(1);');
  writeFileSync(file("dist/esm/otel-bindings.cjs"), "// unbundled");
  await watch(true);
} finally {
  if (safeToRemove) rmSync(cwd, { recursive: true, force: true });
}
