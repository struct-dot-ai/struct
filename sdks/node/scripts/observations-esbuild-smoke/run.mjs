#!/usr/bin/env node
// esbuild smoke check for Observations: packs @struct-ai/sdk, installs the tarball and esbuild in a
// throwaway Node service written in TypeScript, bundles it with `@struct-ai/sdk/esbuild` (ES module
// output, ES module output minified, and CommonJS output with a "use strict" banner), and runs
// each bundle with plain `node`, and the ES module bundles also with the load hook
// (`--import @struct-ai/sdk/observations`, on Node 22.22.3+, 24.13.1+ or 26), against the local stand-in for Struct's API and ingest, which serves definitions
// compiled with the real SIL compiler. For each bundle it checks that:
//
// - the guards carry one module ID per source file (`@acme/esb/src/planner.ts`), not the bundle's;
// - after configuration arrives, a guarded call under an active trace context delivers the event
//   and the span, read back with the codec, with the right values and trace IDs;
// - a dependency bundled from node_modules (strict ES module code, so only the dependency rule
//   keeps guards out) has no guards, and values match a build without the plugin;
// - with `mangleProps` covering the guard protocol's property names (and, with `mangleQuoted`, the
//   site records' quoted keys), the guards still reach the external runtime and capture, and the
//   app's own `JSON` and `parse` keep their names;
// - the text of guarded functions, minified or not, returns and throws the same in this process,
//   where nothing of the bundle exists;
// - with the load hook as well, each function still has one guard layer and only source module
//   IDs, and the hook records no transform failure for the bundle (the plugin's banner marks it);
// - a thrown error's stack position, with --enable-source-maps, matches the build without it.
//
// It also rebuilds one esbuild context after rewriting a package.json in place to a name of the
// same length, keeping its size, inode and modification time (GNU `touch -d`, so Linux), and
// checks the rebuild guards the file under the new name.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.15+ (the load-hook runs are skipped on a
// Node without the hook), npm
// registry access, and Rust (the codec and compiler run through the `node_fixtures` example).
//   node sdks/node/scripts/observations-esbuild-smoke/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { runsElsewhere, startStandIn } from "../observations-smoke-support.mjs";
import {
  FAKE_RUNTIME_RUNNER_SNIPPET,
  FILE_TRACING_MODES,
  recordFileTracingChecks,
  writeFileTracingFixture,
} from "../observations-smoke/file-tracing-fixture.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-esbuild-smoke-"));
const app = join(work, "app");
const SERVICE = "esbuild-svc";
const ENVIRONMENT = "smoke";
const PACKAGE = "@acme/esb";
const TRACE = "4bf92f3577b34da6a3ce929d0e0e4736";
const log = (line) => console.log(line);

const target = (file, symbol) => ({ module: `${PACKAGE}/src/${file}`, symbol });
const definitions = [
  {
    observation: "obs_plan_event",
    definition: {
      target: target("planner.ts", "plan"),
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" }, limit: { read: "args['limit']", type: "int" } },
      emit: { event: { name: "smoke.plan.result", severity: "info", attributes: { "smoke.total": { field: "total" }, "smoke.limit": { field: "limit" } } } },
    },
  },
  {
    observation: "obs_plan_span",
    definition: {
      target: target("planner.ts", "plan"),
      start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: "smoke.plan", kind: "internal", parent: "current", attributes: { "smoke.limit": { field: "limit" } } } },
    },
  },
];
const { api, batches, decode, close } = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT });

const tarball = join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
const esbuildVersion = JSON.parse(readFileSync(join(sdk, "package.json"), "utf8")).devDependencies.esbuild;
mkdirSync(join(app, "src"), { recursive: true });
writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true }));
writeFileSync(join(app, "src", "planner.ts"), "export function plan(limit: number): { total: number } {\n  return { total: limit * 2 };\n}\n\nexport function fail(n: number): never {\n  throw new Error(\"no plan for \" + n);\n}\n\nexport const half = (n: number): number => n / 2;\n");
writeFileSync(
  join(app, "src", "server.ts"),
  `import { context, trace, TraceFlags } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { struct } from "@struct-ai/sdk";
import { depFn } from "dep";
import { plan, fail, half } from "./planner";

const api = process.env.SMOKE_API!;
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
struct.init({ ingestKey: "sk-smoke", endpoint: api, apiUrl: api, serviceName: "${SERVICE}", environment: "${ENVIRONMENT}" });
// Guard layers, counted by the one \`.enter(n\` each has (a minifier renames the guard
// locals).
const layers = (fn: Function) => (String(fn).match(/\\.enter\\(\\d/g) ?? []).length;
const guarded = (fn: Function) => layers(fn) > 0;
async function main() {
  const registry = (globalThis as any)[Symbol.for("struct.observations.runtime/1")];
  const anySlot = () => [...(registry?.owner?.modules ?? [])].some((m: any) => m.slots.some(Boolean));
  for (let i = 0; i < 200 && guarded(plan) && !anySlot(); i++) await new Promise((r) => setTimeout(r, 50));
  const ids = [...(registry?.owner?.modules ?? [])].map((m: any) => m.id);
  const span = trace.setSpanContext(context.active(), { traceId: "${TRACE}", spanId: "00f067aa0ba902b7", traceFlags: TraceFlags.SAMPLED });
  const value = context.with(span, () => plan(21));
  let at = "";
  try { fail(3); } catch (e) { at = String((e as Error).stack).split("\\n")[1]!.trim(); }
  await struct.flush(2000);
  await struct.shutdown(2000);
    const hook = (globalThis as any)[Symbol.for("struct.observations.load-hook/1")];
  const failures = ((globalThis as any)[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.unchangedFiles?.files ?? []).map((f: any) => f.reason);
  const own = { JSON: 1, parse: 2, count_: 3 };
  console.log("RESULT " + JSON.stringify({ configured: anySlot(), ids, value: { ...value, own: own.JSON + own.parse + own.count_ }, names: Object.keys(own), texts: [plan, half, fail].map(String), dep: depFn(5), guarded: { plan: guarded(plan), depFn: guarded(depFn) }, layers: layers(plan), hook: hook?.installed === true, failures, at }));
}
main();
`
);
log(`app: ${app}`);
execFileSync(
  "npm",
  ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, `esbuild@${esbuildVersion}`, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"],
  { cwd: app, stdio: "inherit" }
);
// A strict ES module dependency in a real node_modules folder (not a symlink): only the
// dependency rule keeps guards out of it.
mkdirSync(join(app, "node_modules", "dep"), { recursive: true });
writeFileSync(join(app, "node_modules", "dep", "package.json"), JSON.stringify({ name: "dep", version: "1.0.0", type: "module", exports: "./index.js" }));
writeFileSync(join(app, "node_modules", "dep", "index.js"), "export function depFn(n) {\n  return n - 1;\n}\n");
const hookNode = (() => {
  const [major, minor, patch] = process.versions.node.split(".").map(Number);
  return (major === 22 && (minor > 22 || (minor === 22 && patch >= 3))) || (major === 24 && (minor > 13 || (minor === 13 && patch >= 1))) || major >= 26;
})();

const BUILDS = [
  { name: "esm", out: "dist/server.mjs", options: { format: "esm" } },
  { name: "cjs + use strict banner", out: "dist/server.cjs", options: { format: "cjs", banner: { js: '"use strict";' } } },
  ...(hookNode
    ? [
        { name: "esm + load hook", out: "dist/server-hook.mjs", options: { format: "esm" }, preload: true },
        { name: "esm minified + load hook", out: "dist/server-min.mjs", options: { format: "esm", minify: true }, preload: true },
      ]
    : []),
  // Mangles the guard protocol's property names; the plugin reserves them.
  { name: "esm + mangleProps", out: "dist/server-mangle.mjs", options: { format: "esm" }, mangleProps: "^(?:JSON|parse|enter|exit|slots|modules|module|skipped|id|v|sites|file)$|_$" },
  // With mangleQuoted, the quoted keys of the site and skip records too.
  {
    name: "esm + mangleProps + mangleQuoted",
    out: "dist/server-mangle-quoted.mjs",
    options: { format: "esm", mangleQuoted: true },
    mangleProps: "^(?:JSON|parse|enter|exit|slots|modules|module|skipped|id|v|sites|file|symbol|params|kind|async|line|column|reason|detail)$|_$",
  },
];
if (!hookNode) log(`Node ${process.versions.node} has no load hook: skipping the load-hook runs.`);
const checks = {};
for (const { name, out, options, preload = false, mangleProps } of BUILDS) {
  const results = {};
  for (const withPlugin of [false, true]) {
    const outfile = withPlugin ? out : out.replace("server", "server-plain");
    writeFileSync(
      join(app, "build.mjs"),
      `import { build } from "esbuild";
import { structObservations } from "@struct-ai/sdk/esbuild";
await build({ entryPoints: ["src/server.ts"], bundle: true, platform: "node", sourcemap: "inline", outfile: ${JSON.stringify(outfile)}, external: ["@struct-ai/sdk", "@opentelemetry/*"], ...${JSON.stringify(options)}${mangleProps ? `, mangleProps: new RegExp(${JSON.stringify(mangleProps)})` : ""}, plugins: ${withPlugin ? "[structObservations()]" : "[]"} });`
    );
    execFileSync(process.execPath, ["build.mjs"], { cwd: app, stdio: "inherit" });
    const before = batches.length;
    // Asynchronous, so this process's stand-in keeps answering while the app runs.
    const child = await new Promise((resolve) => {
      // The baseline runs without the hook; the plugin's bundle with it when the build asks.
      const args = [...(preload && withPlugin ? ["--import", "@struct-ai/sdk/observations"] : []), "--enable-source-maps", outfile];
      const proc = spawn(process.execPath, args, { cwd: app, env: { ...process.env, SMOKE_API: api }, timeout: 60_000, killSignal: "SIGKILL" });
      let stdout = "";
      let stderr = "";
      proc.stdout.on("data", (chunk) => (stdout += chunk));
      proc.stderr.on("data", (chunk) => (stderr += chunk));
      proc.on("close", (status) => resolve({ status, stdout, stderr }));
    });
    const line = child.stdout.split("\n").find((text) => text.startsWith("RESULT "));
    const decoded = { events: [], spans: [] };
    batches.slice(before).forEach((batch, index) => {
      const result = decode(batch.body, `${name.replace(/\W+/g, "-")}-${withPlugin}-${index}`);
      decoded.events.push(...(result.events ?? []));
      decoded.spans.push(...(result.spans ?? []));
    });
    results[withPlugin ? "plugin" : "plain"] = { status: child.status, stderr: child.stderr.trim(), result: line ? JSON.parse(line.slice(7)) : null, decoded, text: readFileSync(join(app, outfile), "utf8") };
  }
  const { plain, plugin } = results;
  log(`\n=== ${name}`);
  log(`plain:  ${JSON.stringify(plain.result)}`);
  log(`plugin: ${JSON.stringify(plugin.result)}`);
  log(`events: ${JSON.stringify(plugin.decoded.events.map((e) => ({ event: e.event, trace_id: e.trace_id, fields: e.fields })))}`);
  log(`spans: ${JSON.stringify(plugin.decoded.spans.map((s) => ({ trace_id: s.trace_id, parent: s.parent_span_id })))}`);
  if (plugin.stderr) log(`stderr: ${plugin.stderr.slice(0, 500)}`);
  Object.assign(checks, {
    [`${name}: both runs exit 0`]: plain.status === 0 && plugin.status === 0,
    [`${name}: same values as without the plugin`]: JSON.stringify([plain.result?.value, plain.result?.dep]) === JSON.stringify([plugin.result?.value, plugin.result?.dep]),
    [`${name}: first-party function guarded, dependency not`]: plugin.result?.guarded.plan === true && plugin.result?.guarded.depFn === false && plain.result?.guarded.plan === false,
    [`${name}: one module ID per source file`]: /id: ?"@acme\/esb\/src\/planner\.ts"/.test(plugin.text) && JSON.stringify(plugin.result?.ids.sort()) === JSON.stringify([`${PACKAGE}/src/planner.ts`, `${PACKAGE}/src/server.ts`]),
    [`${name}: event with values and trace`]: plugin.decoded.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "42" && e.fields["smoke.limit"]?.int === "21" && e.trace_id === TRACE),
    [`${name}: span under the active trace`]: plugin.decoded.spans.some((s) => s.trace_id === TRACE && s.parent_span_id === "00f067aa0ba902b7"),
    [`${name}: nothing captured without the plugin`]: plain.decoded.events.length === 0 && plain.decoded.spans.length === 0,
    [`${name}: one guard layer, no transform failure`]: plugin.result?.layers === 1 && plugin.result?.failures.length === 0 && plugin.result?.hook === preload,
    [`${name}: guarded functions' text works elsewhere`]: runsElsewhere(plugin.result?.texts ?? [], [{ total: 42 }, 10.5, "Error: no plan for 21"]),
    [`${name}: same mapped stack position`]: plugin.result?.at.includes("src/planner.ts:6:") && plugin.result?.at.replace("server.", "server-plain.") === plain.result?.at,
  });
  if (mangleProps) checks[`${name}: JSON and parse kept, as count_ is mangled`] = /^JSON,parse,(?!count_)/.test(plugin.result?.names) && !/JSON|parse|count_/.test(plain.result?.names);
}
// One esbuild context, rebuilt in one process: a manifest rewritten in place to a name of the
// same length, keeping its size, inode and modification time to the nanosecond (`touch -d`), as
// two writes in one tick of a coarse file clock would. The package lookup cache must see it.
mkdirSync(join(app, "racy", "src"), { recursive: true });
writeFileSync(join(app, "racy", "package.json"), JSON.stringify({ name: "@acme/aaaa" }));
writeFileSync(join(app, "racy", "src", "fn.ts"), "export function bump(n: number): number {\n  return n + 1;\n}\n");
writeFileSync(
  join(app, "racy.mjs"),
  `import { context } from "esbuild";
import { structObservations } from "@struct-ai/sdk/esbuild";
import { execFileSync } from "node:child_process";
import { readFileSync, statSync, writeFileSync } from "node:fs";
const manifest = "racy/package.json";
const stat = () => { const s = statSync(manifest, { bigint: true }); return { size: String(s.size), ino: String(s.ino), mtimeNs: String(s.mtimeNs) }; };
const ctx = await context({ entryPoints: ["racy/src/fn.ts"], bundle: true, platform: "node", format: "esm", outfile: "dist/racy.mjs", plugins: [structObservations({ include: ["@acme/bbbb/**"] })] });
const results = [];
const build = async (tag) => {
  await ctx.rebuild();
  const text = readFileSync("dist/racy.mjs", "utf8");
  writeFileSync("dist/racy-" + tag + ".mjs", text);
  const { bump } = await import("./dist/racy-" + tag + ".mjs");
  results.push({ tag, stat: stat(), ids: [...text.matchAll(/id: "([^"]+)"/g)].map((m) => m[1]), guards: (text.match(/\\.enter\\(\\d/g) ?? []).length, value: bump(1) });
};
await build("before");
const { mtimeNs } = stat();
writeFileSync(manifest, JSON.stringify({ name: "@acme/bbbb" }));
execFileSync("touch", ["-m", "-d", "@" + (BigInt(mtimeNs) / 1000000000n) + "." + String(BigInt(mtimeNs) % 1000000000n).padStart(9, "0"), manifest]);
await build("after");
await ctx.dispose();
console.log("RACY " + JSON.stringify(results));`
);
const racyOut = execFileSync(process.execPath, ["racy.mjs"], { cwd: app, encoding: "utf8" });
const [beforeRacy, afterRacy] = JSON.parse(racyOut.split("\n").find((text) => text.startsWith("RACY ")).slice(5));
log(`\n=== same-size manifest rewrite in one esbuild context (Node ${process.versions.node})`);
log(`before: ${JSON.stringify(beforeRacy)}`);
log(`after:  ${JSON.stringify(afterRacy)}`);
Object.assign(checks, {
  "manifest rewrite: size, inode and mtimeNs unchanged": JSON.stringify(beforeRacy.stat) === JSON.stringify(afterRacy.stat),
  "manifest rewrite: unguarded under @acme/aaaa before": beforeRacy.guards === 0 && beforeRacy.ids.length === 0,
  "manifest rewrite: guarded under @acme/bbbb after the rebuild": afterRacy.guards === 1 && JSON.stringify(afterRacy.ids) === JSON.stringify(["@acme/bbbb/src/fn.ts"]),
  "manifest rewrite: same result": beforeRacy.value === 2 && afterRacy.value === 2,
});

// preserveFileTracing modes through @struct-ai/sdk/esbuild: omitted, false, true, 'function', 'file'.
writeFileTracingFixture(app);
writeFileSync(
  join(app, "ft-smoke.mjs"),
  `import { build } from "esbuild";
import { structObservations } from "@struct-ai/sdk/esbuild";
const modes = ${JSON.stringify(FILE_TRACING_MODES)};
${FAKE_RUNTIME_RUNNER_SNIPPET}
const out = [];
for (const { label, opts } of modes) {
  const outfile = "dist/ft-" + label + ".mjs";
  await build({
    entryPoints: ["src/ft-probe.js"],
    bundle: true,
    platform: "node",
    format: "esm",
    outfile,
    plugins: [structObservations(opts)],
  });
  out.push({ label, ...(await runProbe("./" + outfile, label)) });
}
console.log("FT " + JSON.stringify(out));
`
);
const ftOut = execFileSync(process.execPath, ["ft-smoke.mjs"], { cwd: app, encoding: "utf8" });
const ftResults = JSON.parse(ftOut.split("\n").find((text) => text.startsWith("FT ")).slice(3));
log(`\n=== preserveFileTracing modes via @struct-ai/sdk/esbuild (Node ${process.versions.node})`);
for (const r of ftResults) log(`  ${r.label}: ${JSON.stringify(r)}`);
recordFileTracingChecks(checks, "esbuild", ftResults);
close();
log("");
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
process.exit(Object.values(checks).every(Boolean) ? 0 : 1);
