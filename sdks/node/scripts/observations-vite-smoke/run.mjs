#!/usr/bin/env node
// Vite and Rollup smoke check for Observations: packs @struct-ai/sdk, installs the tarball, Vite and
// Rollup in a throwaway Node service written in TypeScript, builds its server with
// `@struct-ai/sdk/vite` on Vite 7 and Vite 8 (a Vite SSR build under "type": "module", which names it .js; the same
// with no package type, which names it .mjs; a minified one; and a plain Rollup build), and runs
// each with plain `node`, and the minified one also with the load hook
// (`--import @struct-ai/sdk/observations`, on Node 22.22.3+, 24.13.1+ or 26), against the local
// stand-in for Struct's API and ingest, which serves definitions compiled with the real SIL
// compiler. For each build it checks that:
//
// - the guards carry one module ID per source file (`@acme/vite-svc/src/planner.ts`), not the
//   chunk's;
// - after configuration arrives, a guarded call under an active trace context delivers the event
//   and the span, read back with the codec, with the right values and trace IDs;
// - a dependency in node_modules (strict ES module code) has no guards, and values match a build
//   without the plugin;
// - the text of guarded functions, minified or not, returns and throws the same in this process,
//   where nothing of the bundle exists;
// - property mangling that matches the guards' names shortens the app's own `count_`, and leaves
//   its `JSON` and `parse` and the guards' names alone;
// - with the load hook as well, each function still has one guard layer and only source module
//   IDs, and the hook records no transform failure (the plugin marks the chunk);
// - a thrown error's stack position, with --enable-source-maps, matches the build without it;
// - the browser build of the same code has no guards.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.15+ (the load-hook runs are skipped on a
// Node without the hook), npm registry access, and Rust (the codec and compiler run through the
// `node_fixtures` example).
//   node sdks/node/scripts/observations-vite-smoke/run.mjs
import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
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
const work = mkdtempSync(join(tmpdir(), "observations-vite-smoke-"));
const app = join(work, "app");
const SERVICE = "vite-svc";
const ENVIRONMENT = "smoke";
const PACKAGE = "@acme/vite-svc";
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
    observation: "obs_scale_event",
    definition: {
      target: { module: `${PACKAGE}/lib/multi.js`, symbol: "scale" },
      at: { event: "return" },
      capture: { scaled: { read: "result", type: "int" } },
      emit: { event: { name: "smoke.scale.result", severity: "info", attributes: { "smoke.scaled": { field: "scaled" } } } },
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
// The SDK tests on the Vite major in its dev dependencies; the frameworks have moved to Vite 8
// (Rolldown), so each Vite build runs on both.
const VITE_8 = "^8.4.1";
const devDependencies = JSON.parse(readFileSync(join(sdk, "package.json"), "utf8")).devDependencies;
// Exercise the same Rollup build as npm ci, including the copy consumed by Vite.
const rollupVersion = JSON.parse(readFileSync(join(sdk, "package-lock.json"), "utf8")).packages["node_modules/rollup"].version;
mkdirSync(join(app, "src"), { recursive: true });
const packageJson = (type) => writeFileSync(join(app, "package.json"), JSON.stringify({ name: PACKAGE, version: "0.0.0", private: true, ...(type ? { type } : {}) }));
packageJson("module");
writeFileSync(join(app, "src", "planner.ts"), "export function plan(limit: number): { total: number } {\n  return { total: limit * 2 };\n}\n\nexport function fail(n: number): never {\n  throw new Error(\"no plan for \" + n);\n}\n\nexport const half = (n: number): number => n / 2;\n");
writeFileSync(
  join(app, "src", "server.ts"),
  `import { context, trace, TraceFlags } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { struct } from "@struct-ai/sdk";
import { depFn } from "dep";
import { plan, fail, half } from "./planner.ts";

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
  ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, `vite@${devDependencies.vite}`, `vite8@npm:vite@${VITE_8}`, `rollup@${rollupVersion}`, `esbuild@${devDependencies.esbuild}`, "terser@5", "@rollup/plugin-typescript@12", "tslib@2", `typescript@${devDependencies.typescript}`, `@types/node@${devDependencies["@types/node"]}`, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"],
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

// Vite builds the server with its SSR build; Rollup with a TypeScript step after the plugin.
// Property mangling that matches the guards' property names (and the app's own `count_`). Terser
// keeps built-in names such as `JSON` and `parse` by itself unless `builtins` is on.
const MANGLE = "/^(?:JSON|parse|module|modules|enter|exit|sites|slots|id|v|symbol|kind|params|line|column)$|_$/";
const TERSER = `terserOptions: { mangle: { properties: { builtins: true, regex: ${MANGLE} } } }`;
const VITE = (vite, { minify = false, entry = "src/server.ts", config = "", build = "" }, plugin) => `import { build } from "${vite}";
import { structObservations } from "@struct-ai/sdk/vite";
const [outDir] = process.argv.slice(2);
await build({ configFile: false, logLevel: "warn", ${config} build: { ssr: "${entry}", outDir, sourcemap: true, minify: ${JSON.stringify(minify)}, emptyOutDir: true, ${build} }, plugins: ${plugin ? "[structObservations()]" : "[]"} });`;
const ROLLUP = (entry, plugin) => `import { rollup } from "rollup";
import { transformSync } from "esbuild";
import { structObservations } from "@struct-ai/sdk/vite";
const [outDir] = process.argv.slice(2);
const typescript = { name: "ts", transform(code, id) { if (!id.endsWith(".ts")) return null; const out = transformSync(code, { loader: "ts", sourcemap: "external", sourcefile: id, tsconfigRaw: { compilerOptions: { experimentalDecorators: true } } }); return { code: out.code, map: out.map }; } };
const bundle = await rollup({ input: "${entry}", external: (id) => !id.startsWith(".") && !id.startsWith("/"), plugins: [${plugin ? "structObservations(), " : ""}typescript] });
await bundle.write({ dir: outDir, format: "es", sourcemap: true });
await bundle.close();`;
const BUILDS = [
  ...[
    ["vite", "Vite 7"],
    ["vite8", "Vite 8"],
  ].flatMap(([vite, label]) => [
    { name: `${label} ssr, "type": "module" (.js)`, type: "module", script: VITE.bind(null, vite, {}), file: "server.js" },
    { name: `${label} ssr, no package type (.mjs)`, type: undefined, script: VITE.bind(null, vite, {}), file: "server.mjs" },
    ...(hookNode ? [{ name: `${label} ssr minified + load hook`, type: "module", script: VITE.bind(null, vite, { minify: true }), file: "server.js", preload: true }] : []),
    // Vite 8 transforms TypeScript with Oxc, which has no property mangling: its esbuild option
    // is checked to change nothing.
    { name: `${label} ssr, esbuild mangleProps matching the guards`, type: "module", script: VITE.bind(null, vite, { config: `esbuild: { mangleProps: ${MANGLE} },` }), file: "server.js", mangled: vite === "vite" },
    { name: `${label} ssr, Terser mangling properties matching the guards`, type: "module", script: VITE.bind(null, vite, { minify: "terser", build: `${TERSER},` }), file: "server.js", mangled: true },
    // The same, set only for the SSR environment, which replaces the top level's options there.
    { name: `${label} ssr, Terser mangling under environments.ssr.build`, type: "module", script: VITE.bind(null, vite, { config: `environments: { ssr: { build: { minify: "terser", ${TERSER} } } },` }), file: "server.js", mangled: true },
  ]),
  { name: "rollup, ES module output", type: "module", script: ROLLUP.bind(null, "src/server.ts"), file: "server.js" },
];
if (!hookNode) log(`Node ${process.versions.node} has no load hook: skipping the load-hook runs.`);
const checks = {};
// Builds the app with and without the plugin and runs each build against the stand-in.
async function buildAndRun(tag, { type, script, file, preload = false }) {
  packageJson(type);
  const results = {};
  for (const withPlugin of [false, true]) {
    const outDir = `dist/${tag}-${withPlugin ? "plugin" : "plain"}`;
    writeFileSync(join(app, "build.mjs"), script(withPlugin));
    execFileSync(process.execPath, ["build.mjs", outDir], { cwd: app, stdio: "inherit" });
    const outfile = join(outDir, file);
    const before = batches.length;
    // Asynchronous, so this process's stand-in keeps answering while the app runs.
    const child = await new Promise((resolve) => {
      // The baseline runs without the hook; the plugin's build with it when the build asks.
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
    batches.slice(before).forEach((batch, n) => {
      const result = decode(batch.body, `${tag}-${withPlugin}-${n}`);
      decoded.events.push(...(result.events ?? []));
      decoded.spans.push(...(result.spans ?? []));
    });
    const text = readdirSync(join(app, outDir)).filter((name) => /\.m?js$/.test(name)).map((name) => readFileSync(join(app, outDir, name), "utf8")).join("\n");
    results[withPlugin ? "plugin" : "plain"] = { status: child.status, stderr: child.stderr.trim(), result: line ? JSON.parse(line.slice(7)) : null, decoded, text };
  }
  return results;
}
for (const [index, build] of BUILDS.entries()) {
  const { name, preload = false, mangled = false } = build;
  const { plain, plugin } = await buildAndRun(index, build);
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
    [`${name}: one module ID per source file`]: /id: ?["`]@acme\/vite-svc\/src\/planner\.ts["`]/.test(plugin.text) && JSON.stringify(plugin.result?.ids.sort()) === JSON.stringify([`${PACKAGE}/src/planner.ts`, `${PACKAGE}/src/server.ts`]),
    [`${name}: event with values and trace`]: plugin.decoded.events.some((e) => e.event === "smoke.plan.result" && e.fields["smoke.total"]?.int === "42" && e.fields["smoke.limit"]?.int === "21" && e.trace_id === TRACE),
    [`${name}: span under the active trace`]: plugin.decoded.spans.some((s) => s.trace_id === TRACE && s.parent_span_id === "00f067aa0ba902b7"),
    [`${name}: nothing captured without the plugin`]: plain.decoded.events.length === 0 && plain.decoded.spans.length === 0,
    [`${name}: one guard layer, no transform failure`]: plugin.result?.layers === 1 && plugin.result?.failures.length === 0 && plugin.result?.hook === preload,
    [`${name}: guarded functions' text works elsewhere`]: runsElsewhere(plugin.result?.texts ?? [], [{ total: 42 }, 10.5, "Error: no plan for 21"]),
    [`${name}: same mapped stack position`]: plugin.result?.at.includes("src/planner.ts:6:") && plugin.result?.at === plain.result?.at,
  });
  if (mangled) checks[`${name}: the app's own properties were mangled`] = !plain.text.includes(".count_") && !plugin.text.includes(".count_");
  if (mangled) checks[`${name}: JSON and parse kept, as count_ is mangled`] = /^JSON,parse,(?!count_)/.test(plugin.result?.names) && !/JSON|parse|count_/.test(plain.result?.names);
}

// Compiled JavaScript that brings its own source map: esbuild output with an external map
// (lib/failing.js), JSX with an inline map (lib/boom.jsx), and one file bundled from two sources
// (lib/multi.js). Each throw sits at a different line in a differently named original.
packageJson("module");
mkdirSync(join(app, "orig"), { recursive: true });
writeFileSync(join(app, "orig", "failing.ts"), "// failing\n\n\nexport function fail(n: number): never {\n  throw new Error(\"fail \" + n);\n}\n");
writeFileSync(join(app, "orig", "boom.tsx"), "\nexport function boom(n: number): never {\n    throw new Error(\"boom \" + n);\n}\n");
writeFileSync(join(app, "orig", "a.ts"), "\n\n\n\n\n\nexport function multiFail(n: number): never {\n      throw new Error(\"multi \" + n);\n}\n");
writeFileSync(join(app, "orig", "late.tsx"), "\n\n\n\n\nexport function late(n: number): never {\n  throw new Error(\"late \" + n);\n}\n");
writeFileSync(join(app, "orig", "b.ts"), "export function scale(n: number): number {\n  return n * 3;\n}\n");
writeFileSync(join(app, "orig", "multi.ts"), 'export { multiFail } from "./a";\nexport { scale } from "./b";\n');
writeFileSync(
  join(app, "compile.mjs"),
  `import { buildSync } from "esbuild";
buildSync({ entryPoints: ["orig/failing.ts"], outfile: "lib/failing.js", format: "esm", sourcemap: "linked" });
buildSync({ entryPoints: ["orig/boom.tsx"], outfile: "lib/boom.jsx", format: "esm", sourcemap: "inline", jsx: "preserve" });
buildSync({ entryPoints: ["orig/multi.ts"], outfile: "lib/multi.js", format: "esm", bundle: true, sourcemap: "linked" });
buildSync({ entryPoints: ["orig/boom.tsx"], outfile: "lib/boom.ref.mjs", format: "esm", sourcemap: "inline", jsx: "preserve" });
buildSync({ entryPoints: ["orig/late.tsx"], outfile: "lib/late.jsx", format: "esm", sourcemap: "inline", jsx: "preserve" });`
);
execFileSync(process.execPath, ["compile.mjs"], { cwd: app, stdio: "inherit" });
// Two directives in one file (lib/late.jsx): an earlier block comment naming a wrong map, then
// the real one, which Node uses.
const wrongMap = Buffer.from(JSON.stringify({ version: 3, sources: ["../orig/wrong.ts"], names: [], mappings: "AAAA;AACA;AACA" })).toString("base64");
const late = readFileSync(join(app, "lib", "late.jsx"), "utf8").replace(/\/\/# sourceMappingURL=/, `/*# sourceMappingURL=data:application/json;base64,${wrongMap} */\n//# sourceMappingURL=`);
writeFileSync(join(app, "lib", "late.jsx"), late);
writeFileSync(join(app, "lib", "late.ref.mjs"), late);
const MAPS_BODY = (imports) => `${imports}
const layers = (fn) => (String(fn).match(/\\.enter\\(\\d/g) ?? []).length;
const at = (fn) => { try { fn(); } catch (e) { const frame = String(e.stack).split("\\n")[1]; return { message: e.message, at: frame.slice(frame.indexOf("(") + 1, -1) }; } };
export const result = () => ({ errors: { fail: at(() => fail(1)), boom: at(() => boom(2)), multi: at(() => multiFail(3)), late: at(() => late(4)) }, layers: [fail, boom, multiFail, scale, late].map(layers) });
`;
// The reference: Node runs the compiled files directly and maps each throw with their own maps.
writeFileSync(join(app, "reference.mjs"), MAPS_BODY('import { fail } from "./lib/failing.js";\nimport { boom } from "./lib/boom.ref.mjs";\nimport { multiFail, scale } from "./lib/multi.js";\nimport { late } from "./lib/late.ref.mjs";') + 'console.log("RESULT " + JSON.stringify(result()));\n');
const reference = JSON.parse(execFileSync(process.execPath, ["--enable-source-maps", "reference.mjs"], { cwd: app, encoding: "utf8" }).split("\n").find((text) => text.startsWith("RESULT ")).slice(7));
log(`\n=== compiled JavaScript run directly: ${JSON.stringify(reference.errors)}`);
checks["Node maps a file with two directives through the last"] = reference.errors.late.at.endsWith("orig/late.tsx:7:9");
writeFileSync(
  join(app, "src", "maps.ts"),
  `import { context, trace, TraceFlags } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { struct } from "@struct-ai/sdk";
${MAPS_BODY('import { fail } from "../lib/failing.js";\nimport { boom } from "../lib/boom.jsx";\nimport { multiFail, scale } from "../lib/multi.js";\nimport { late } from "../lib/late.jsx";')}
const api = process.env.SMOKE_API;
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
struct.init({ ingestKey: "sk-smoke", endpoint: api, apiUrl: api, serviceName: "${SERVICE}", environment: "${ENVIRONMENT}" });
async function main() {
  const registry = globalThis[Symbol.for("struct.observations.runtime/1")];
  const anySlot = () => [...(registry?.owner?.modules ?? [])].some((m) => m.slots.some(Boolean));
  for (let i = 0; i < 200 && layers(scale) > 0 && !anySlot(); i++) await new Promise((r) => setTimeout(r, 50));
  const span = trace.setSpanContext(context.active(), { traceId: "${TRACE}", spanId: "00f067aa0ba902b7", traceFlags: TraceFlags.SAMPLED });
  const value = context.with(span, () => scale(14));
  const ids = [...(registry?.owner?.modules ?? [])].map((m) => m.id).sort();
  await struct.flush(2000);
  await struct.shutdown(2000);
  console.log("RESULT " + JSON.stringify({ ...result(), value, ids }));
}
main();
`
);
for (const [tag, build] of [
  ["Vite 7", { script: VITE.bind(null, "vite", { entry: "src/maps.ts" }) }],
  ["Vite 8", { script: VITE.bind(null, "vite8", { entry: "src/maps.ts" }) }],
  ["rollup", { script: ROLLUP.bind(null, "src/maps.ts") }],
]) {
  const name = `${tag}, compiled JavaScript with its own source maps`;
  const { plain, plugin } = await buildAndRun(`maps-${tag.replace(/ /g, "")}`, { type: "module", file: "maps.js", ...build });
  log(`\n=== ${name}`);
  log(`plain:  ${JSON.stringify(plain.result)}`);
  log(`plugin: ${JSON.stringify(plugin.result)}`);
  if (plugin.stderr) log(`stderr: ${plugin.stderr.slice(0, 500)}`);
  Object.assign(checks, {
    [`${name}: both runs exit 0`]: plain.status === 0 && plugin.status === 0,
    [`${name}: same values and errors as without the plugin`]:
      plain.result?.value === 42 && plugin.result?.value === 42 && JSON.stringify(Object.values(plain.result?.errors ?? {}).map((e) => e.message)) === JSON.stringify(Object.values(plugin.result?.errors ?? {}).map((e) => e.message)),
    [`${name}: one guard layer in each compiled function`]: JSON.stringify(plugin.result?.layers) === "[1,1,1,1,1]" && JSON.stringify(plain.result?.layers) === "[0,0,0,0,0]",
    [`${name}: each throw maps to its original file, line and column`]: JSON.stringify(plugin.result?.errors) === JSON.stringify(reference.errors),
    [`${name}: the compiled files' module IDs`]: JSON.stringify(plugin.result?.ids) === JSON.stringify([`${PACKAGE}/lib/boom.jsx`, `${PACKAGE}/lib/failing.js`, `${PACKAGE}/lib/late.jsx`, `${PACKAGE}/lib/multi.js`, `${PACKAGE}/src/maps.ts`]),
    [`${name}: event decoded from the bundled two-source file`]: plugin.decoded.events.some((e) => e.event === "smoke.scale.result" && e.fields["smoke.scaled"]?.int === "42" && e.trace_id === TRACE),
  });
}

// Own maps at the edges: a source named with `#` (escaped in an external map), a block directive
// holding CR, U+2028 and U+2029 before a throw, decorated TypeScript with an inline map, an
// earlier directive with text after its URL, a lone directive with text after its URL (Node
// ignores it, esbuild reads it, and so does the plugin), and an indexed map (left unguarded).
writeFileSync(join(app, "tsconfig.json"), JSON.stringify({ compilerOptions: { experimentalDecorators: true } }));
writeFileSync(join(app, "orig", "name#part.ts"), "\n\nexport function hashed(n: number): never {\n  throw new Error(\"hashed \" + n);\n}\n");
const dataUrl = (map) => `data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString("base64")}`;
// lib/sep.js holds a block directive whose line breaks are CR, U+2028 and U+2029 (8 lines as
// Node counts them); its map sends each line's start 3 lines down in orig/sep.ts.
const sepText = `\n/*# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/wrong.ts"], names: [], mappings: "AAAA" })}\r\u2028\u2029*/\nexport function sepFail(n) {\n    throw new Error("sep " + n);\n}\n`;
writeFileSync(join(app, "orig", "sep.ts"), "// 1\n// 2\n// 3\n" + sepText);
mkdirSync(join(app, "lib"), { recursive: true });
writeFileSync(join(app, "lib", "sep.js"), `${sepText}//# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/sep.ts"], names: [], mappings: ["AAGA", ..."1234567".split("").map(() => "AACA")].join(";") })}\n`);
writeFileSync(join(app, "orig", "suffix.tsx"), "\n\n\n\nexport function suffixed(n: number): never {\n  throw new Error(\"suffixed \" + n);\n}\n");
writeFileSync(join(app, "orig", "lone.tsx"), "\nexport function lone(n: number): never {\n  throw new Error(\"lone \" + n);\n}\n");
writeFileSync(join(app, "orig", "sectioned.tsx"), "\n\n\n\n\n\n\n\nexport function sectioned(n: number): never {\n  throw new Error(\"sectioned \" + n);\n}\n");
writeFileSync(
  join(app, "compile-edge.mjs"),
  `import { buildSync } from "esbuild";
import { readFileSync, writeFileSync } from "node:fs";
buildSync({ entryPoints: ["orig/name#part.ts"], outfile: "lib/hash.js", format: "esm", sourcemap: "linked" });
const map = JSON.parse(readFileSync("lib/hash.js.map", "utf8"));
writeFileSync("lib/hash.js.map", JSON.stringify({ ...map, sources: ["../orig/name%23part.ts"] }));
for (const name of ["suffix", "lone", "sectioned"]) buildSync({ entryPoints: ["orig/" + name + ".tsx"], outfile: "lib/" + name + ".jsx", format: "esm", sourcemap: "inline", jsx: "preserve" });`
);
execFileSync(process.execPath, ["compile-edge.mjs"], { cwd: app, stdio: "inherit" });
const inlineMap = (text) => JSON.parse(Buffer.from(/sourceMappingURL=data:application\/json;base64,(\S+)/.exec(text)[1], "base64").toString());
const suffixText = readFileSync(join(app, "lib", "suffix.jsx"), "utf8").replace(/\/\/# sourceMappingURL=/, `/*# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/wrong.ts"], names: [], mappings: "AAAA;AACA;AACA" })} generated by compiler */\n//# sourceMappingURL=`);
writeFileSync(join(app, "lib", "suffix.jsx"), suffixText);
writeFileSync(join(app, "lib", "suffix.ref.mjs"), suffixText);
const loneText = readFileSync(join(app, "lib", "lone.jsx"), "utf8");
writeFileSync(join(app, "lib", "lone.clean.mjs"), loneText);
writeFileSync(join(app, "lib", "lone.jsx"), loneText.replace(/(sourceMappingURL=\S+)\n?$/, "$1 generated by compiler\n"));
const sectionedText = readFileSync(join(app, "lib", "sectioned.jsx"), "utf8");
writeFileSync(join(app, "lib", "sectioned.jsx"), sectionedText.replace(/sourceMappingURL=\S+/, `sourceMappingURL=${dataUrl({ version: 3, sections: [{ offset: { line: 0, column: 0 }, map: inlineMap(sectionedText) }] })}`));
writeFileSync(join(app, "lib", "sep.ref.mjs"), readFileSync(join(app, "lib", "sep.js"), "utf8"));
writeFileSync(join(app, "lib", "hash.ref.mjs"), readFileSync(join(app, "lib", "hash.js"), "utf8"));
// Decorated TypeScript whose inline map moves every line down 4 (the original's first 4 lines
// are comments), each line's start mapped.
const decoLines = ["function logged(_t: any, _k: string, d: PropertyDescriptor) { return d; }", "export class Deco {", "  @logged", "  explode(n: number): never {", "    throw new Error(\"deco \" + n);", "  }", "}", "export const deco = new Deco();"];
writeFileSync(join(app, "orig", "deco.ts"), ["// 1", "// 2", "// 3", "// 4", ...decoLines, ""].join("\n"));
writeFileSync(join(app, "lib", "deco.ts"), [...decoLines, `//# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/deco.ts"], names: [], mappings: ["AAIA", ...decoLines.slice(1).map(() => "AACA")].join(";") })}`, ""].join("\n"));
// Own maps naming sources by URL: an inline https: one and an external webpack: one (left
// unguarded, since bundlers resolve every source as a path).
const urlMap = (source) => ({ version: 3, sources: [source], names: [], mappings: "AAAA;AACA;AACA" });
writeFileSync(join(app, "lib", "remote.js"), `export function remote(n) {\n  throw new Error("remote " + n);\n}\n//# sourceMappingURL=${dataUrl(urlMap("https://example.invalid/original.ts"))}\n`);
writeFileSync(join(app, "lib", "packed.js"), 'export function packed(n) {\n  throw new Error("packed " + n);\n}\n//# sourceMappingURL=packed.js.map\n');
writeFileSync(join(app, "lib", "packed.js.map"), JSON.stringify(urlMap("webpack:///src/original.ts")));
// Own maps whose five-field mappings name an entry of a missing (inline) or null (external)
// `names`: left unguarded, as Rollup would fail reading them.
writeFileSync(join(app, "lib", "nameless.js"), `export function nameless(n) {\n  throw new Error("nameless " + n);\n}\n//# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/nameless.ts"], mappings: "AAAAA;AACA;AACA" })}\n`);
writeFileSync(join(app, "lib", "null-names.js"), 'export function nullNames(n) {\n  throw new Error("null names " + n);\n}\n//# sourceMappingURL=null-names.js.map\n');
writeFileSync(join(app, "lib", "null-names.js.map"), JSON.stringify({ version: 3, sources: ["../orig/null-names.ts"], names: null, mappings: "AAAAA;AACA;AACA" }));
const EDGE_BODY = (imports) => `${imports}
const layers = (fn) => (String(fn).match(/\\.enter\\(\\d/g) ?? []).length;
const at = (fn) => { try { fn(); } catch (e) { const frame = String(e.stack).split("\\n")[1]; return { message: e.message, at: frame.slice(frame.indexOf("(") + 1, -1) }; } };
console.log("RESULT " + JSON.stringify({ errors: { hash: at(() => hashed(1)), sep: at(() => sepFail(2)), deco: at(() => deco.explode(3)), suffix: at(() => suffixed(4)), lone: at(() => lone(5)), sectioned: at(() => sectioned(6)), remote: at(() => remote(7)), packed: at(() => packed(8)), nameless: at(() => nameless(9)), nullNames: at(() => nullNames(10)) }, layers: [hashed, sepFail, deco.explode, suffixed, lone, sectioned, remote, packed, nameless, nullNames].map(layers) }));
`;
writeFileSync(join(app, "edge-reference.mjs"), EDGE_BODY('import { hashed } from "./lib/hash.ref.mjs";\nimport { sepFail } from "./lib/sep.ref.mjs";\nimport { suffixed } from "./lib/suffix.ref.mjs";\nimport { lone } from "./lib/lone.clean.mjs";\nconst sectioned = () => {};\nconst remote = () => {};\nconst packed = () => {};\nconst nameless = () => {};\nconst nullNames = () => {};\nconst deco = { explode() {} };'));
const edgeReference = JSON.parse(execFileSync(process.execPath, ["--enable-source-maps", "edge-reference.mjs"], { cwd: app, encoding: "utf8" }).split("\n").find((text) => text.startsWith("RESULT ")).slice(7)).errors;
log(`\n=== edge files run directly: ${JSON.stringify(edgeReference)}`);
checks["Node maps the edge files to their originals (# name, separators, suffixed earlier directive)"] =
  edgeReference.hash.at === `${join(app, "orig", "name#part.ts")}:4:9` && edgeReference.sep.at === `${join(app, "orig", "sep.ts")}:10:1` && edgeReference.suffix.at === `${join(app, "orig", "suffix.tsx")}:6:9` && edgeReference.lone.at === `${join(app, "orig", "lone.tsx")}:3:9`;
writeFileSync(join(app, "src", "edge.ts"), EDGE_BODY('// @ts-nocheck\nimport { hashed } from "../lib/hash.js";\nimport { sepFail } from "../lib/sep.js";\nimport { deco } from "../lib/deco.ts";\nimport { suffixed } from "../lib/suffix.jsx";\nimport { lone } from "../lib/lone.jsx";\nimport { sectioned } from "../lib/sectioned.jsx";\nimport { remote } from "../lib/remote.js";\nimport { packed } from "../lib/packed.js";\nimport { nameless } from "../lib/nameless.js";\nimport { nullNames } from "../lib/null-names.js";\nexport const done = true;'));
for (const [tag, build] of [
  ["Vite 7", { script: VITE.bind(null, "vite", { entry: "src/edge.ts" }) }],
  ["Vite 8", { script: VITE.bind(null, "vite8", { entry: "src/edge.ts" }) }],
  ["rollup", { script: ROLLUP.bind(null, "src/edge.ts") }],
]) {
  const name = `${tag}, own maps at the edges`;
  const { plain, plugin } = await buildAndRun(`edge-${tag.replace(/ /g, "")}`, { type: "module", file: "edge.js", ...build });
  log(`\n=== ${name}`);
  log(`plain:  ${JSON.stringify(plain.result)}`);
  log(`plugin: ${JSON.stringify(plugin.result)}`);
  if (plugin.stderr) log(`stderr: ${plugin.stderr.slice(0, 500)}`);
  const errors = plugin.result?.errors ?? {};
  Object.assign(checks, {
    [`${name}: both runs exit 0`]: plain.status === 0 && plugin.status === 0,
    [`${name}: same errors as without the plugin`]: JSON.stringify(Object.values(plain.result?.errors ?? {}).map((e) => e.message)) === JSON.stringify(Object.values(errors).map((e) => e.message)),
    // A TypeScript file with its own map stays unguarded in plain Rollup, where a TypeScript
    // plugin may own its loading.
    [`${name}: one guard layer each, none in the indexed-map, URL-source and malformed-names files`]:
      JSON.stringify(plugin.result?.layers) === (tag === "rollup" ? "[1,1,0,1,1,0,0,0,0,0]" : "[1,1,1,1,1,0,0,0,0,0]") && JSON.stringify(plain.result?.layers) === "[0,0,0,0,0,0,0,0,0,0]",
    [`${name}: # name, separators and suffixed earlier directive map as Node maps them`]: ["hash", "sep", "suffix"].every((key) => errors[key]?.at === edgeReference[key].at),
    [`${name}: a lone suffixed directive maps as its clean copy does in Node`]: errors.lone?.at === edgeReference.lone.at,
    [`${name}: decorated TypeScript maps to its original line`]: errors.deco?.at === (tag === "rollup" ? plain.result?.errors.deco.at : `${join(app, "orig", "deco.ts")}:9:1`),
    [`${name}: the URL-source and malformed-names files map as without the plugin`]: ["remote", "packed", "nameless", "nullNames"].every((key) => errors[key]?.at === plain.result?.errors[key].at),
    [`${name}: the indexed-map file maps as without the plugin`]: errors.sectioned?.at === plain.result?.errors.sectioned.at,
  });
}

// Two Node server environments building at once with one shared plugin instance
// (`builder.sharedPlugins`): environment `a` pauses in a later plugin's `load` of the indexed-map
// file, after Struct's `load` has seen it, while environment `b` builds from start to end; then
// `a` finishes. The indexed-map file must stay unguarded and the flat-map files keep one layer.
const atFrame = 'const at = (fn) => { try { fn(); } catch (e) { const frame = String(e.stack).split("\\n")[1]; return frame.slice(frame.indexOf("(") + 1, -1); } return ""; };\nconst layers = (fn) => (String(fn).match(/\\.enter\\(\\d/g) ?? []).length;';
writeFileSync(join(app, "src", "env-a.ts"), `// @ts-nocheck\nimport { sectioned } from "../lib/sectioned.jsx";\nimport { fail } from "../lib/failing.js";\n${atFrame}\nexport const done = true;\nconsole.log("RESULT " + JSON.stringify({ at: [at(() => sectioned(1)), at(() => fail(2))], layers: [sectioned, fail].map(layers) }));\n`);
writeFileSync(join(app, "src", "env-b.ts"), `// @ts-nocheck\nimport { boom } from "../lib/boom.jsx";\n${atFrame}\nexport const done = true;\nconsole.log("RESULT " + JSON.stringify({ at: [at(() => boom(3))], layers: [boom].map(layers) }));\n`);
const SHARED = (vite, plugin) => `import { createBuilder } from "${vite}";
import { structObservations } from "@struct-ai/sdk/vite";
const [outDir] = process.argv.slice(2);
const events = [];
let release;
const gate = new Promise((resolve) => (release = resolve));
let paused;
const pausedAt = new Promise((resolve) => (paused = resolve));
const pause = {
  name: "pause",
  async load(id) {
    if (this.environment?.name === "a" && id.endsWith("sectioned.jsx")) {
      events.push("a paused in load");
      paused();
      await gate;
      events.push("a resumed");
    }
    return null;
  },
};
const environment = (entry, dir) => ({ consumer: "server", build: { ssr: true, outDir: outDir + "/" + dir, sourcemap: true, minify: false, emptyOutDir: true, rollupOptions: { input: entry } } });
const builder = await createBuilder({ configFile: false, logLevel: "warn", builder: { sharedPlugins: true }, plugins: [${plugin ? "structObservations(), " : ""}pause], environments: { a: environment("src/env-a.ts", "a"), b: environment("src/env-b.ts", "b") } });
const first = builder.build(builder.environments.a);
await pausedAt;
await builder.build(builder.environments.b);
events.push("b built");
release();
await first;
events.push("a built");
const unchanged = (globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.observations?.unchangedFiles?.files ?? []).map((f) => f.file.split("/").pop() + ":" + f.reason);
console.log("BUILD " + JSON.stringify({ events, unchanged }));`;
for (const [vite, label] of [
  ["vite", "Vite 7"],
  ["vite8", "Vite 8"],
]) {
  const name = `${label}, two environments building at once with a shared plugin`;
  const runs = {};
  for (const withPlugin of [false, true]) {
    const outDir = `dist/shared-${vite}-${withPlugin ? "plugin" : "plain"}`;
    writeFileSync(join(app, "build.mjs"), SHARED(vite, withPlugin));
    const built = execFileSync(process.execPath, ["build.mjs", outDir], { cwd: app, encoding: "utf8" });
    const run = (dir) => {
      const file = readdirSync(join(app, outDir, dir)).find((entry) => /^env-[ab]\.m?js$/.test(entry));
      const out = execFileSync(process.execPath, ["--enable-source-maps", join(outDir, dir, file)], { cwd: app, encoding: "utf8" });
      return JSON.parse(out.split("\n").find((text) => text.startsWith("RESULT ")).slice(7));
    };
    runs[withPlugin ? "plugin" : "plain"] = { build: JSON.parse(built.split("\n").find((text) => text.startsWith("BUILD ")).slice(6)), a: run("a"), b: run("b") };
  }
  const { plain, plugin } = runs;
  log(`\n=== ${name}`);
  log(`plain:  ${JSON.stringify(plain)}`);
  log(`plugin: ${JSON.stringify(plugin)}`);
  Object.assign(checks, {
    [`${name}: b built while a was paused after Struct's load`]: JSON.stringify(plugin.build.events) === JSON.stringify(["a paused in load", "b built", "a resumed", "a built"]),
    [`${name}: the indexed-map file unguarded, recorded as source_map_error`]: plugin.a.layers[0] === 0 && plugin.build.unchanged.includes("sectioned.jsx:source_map_error"),
    [`${name}: flat-map files guarded once in both environments`]: plugin.a.layers[1] === 1 && plugin.b.layers[0] === 1 && plain.a.layers[1] === 0 && plain.b.layers[0] === 0,
    [`${name}: the indexed-map throw where the build without the plugin puts it`]: plugin.a.at[0] === plain.a.at[0],
    [`${name}: the flat-map throws where Node puts them for the compiled files`]: plugin.a.at[1] === reference.errors.fail.at && plugin.b.at[0] === reference.errors.boom.at,
  });
}

// Rollup with @rollup/plugin-typescript, which compiles in `load`: typed files with their own
// inline and external maps still build and keep the compiler's output, unguarded.
writeFileSync(join(app, "lib", "typed-inline.ts"), `export function typedInline(n: number): number {\n  if (n < 0) throw new Error("typed inline " + n);\n  return n * 7;\n}\n//# sourceMappingURL=${dataUrl({ version: 3, sources: ["../orig/typed-inline.ts"], names: [], mappings: "AAAA;AACA;AACA;AACA" })}\n`);
writeFileSync(join(app, "lib", "typed-external.ts"), "export function typedExternal(n: number): number {\n  if (n < 0) throw new Error(\"typed external \" + n);\n  return n * 11;\n}\n//# sourceMappingURL=typed-external.ts.map\n");
writeFileSync(join(app, "lib", "typed-external.ts.map"), JSON.stringify({ version: 3, sources: ["../orig/typed-external.ts"], names: [], mappings: "AAAA;AACA;AACA;AACA" }));
writeFileSync(join(app, "src", "typed.ts"), `import { typedInline } from "../lib/typed-inline";
import { typedExternal } from "../lib/typed-external";
const layers = (fn: Function): number => (String(fn).match(/\\.enter\\(\\d/g) ?? []).length;
const at = (fn: () => void): string => { try { fn(); } catch (e) { const frame = String((e as Error).stack).split("\\n")[1]!; return frame.slice(frame.indexOf("(") + 1, -1); } return ""; };
export function report(): void {
  console.log("RESULT " + JSON.stringify({ values: [typedInline(1), typedExternal(1)], at: [at(() => typedInline(-1)), at(() => typedExternal(-1))], layers: [typedInline, typedExternal, report].map(layers) }));
}
report();
`);
writeFileSync(join(app, "tsconfig.typed.json"), JSON.stringify({ compilerOptions: { module: "esnext", moduleResolution: "bundler", target: "es2022", sourceMap: true, strict: true, skipLibCheck: true }, include: ["src/typed.ts", "lib/typed-*.ts"] }));
const ROLLUP_TS = (plugin) => `import { rollup } from "rollup";
import typescript from "@rollup/plugin-typescript";
import { structObservations } from "@struct-ai/sdk/vite";
const [outDir] = process.argv.slice(2);
const bundle = await rollup({ input: "src/typed.ts", onwarn: () => {}, plugins: [${plugin ? "structObservations(), " : ""}typescript({ tsconfig: "tsconfig.typed.json", compilerOptions: { outDir } })] });
await bundle.write({ dir: outDir, format: "es", sourcemap: true });
await bundle.close();`;
{
  const name = "rollup + @rollup/plugin-typescript, typed files with their own maps";
  const { plain, plugin } = await buildAndRun("typed", { type: "module", file: "typed.js", script: ROLLUP_TS });
  log(`\n=== ${name}`);
  log(`plain:  ${JSON.stringify(plain.result)}`);
  log(`plugin: ${JSON.stringify(plugin.result)}`);
  if (plugin.stderr) log(`stderr: ${plugin.stderr.slice(0, 500)}`);
  Object.assign(checks, {
    [`${name}: both build and run`]: plain.status === 0 && plugin.status === 0,
    [`${name}: same values and stack positions`]: JSON.stringify([plain.result?.values, plain.result?.at]) === JSON.stringify([plugin.result?.values, plugin.result?.at]) && JSON.stringify(plain.result?.values) === "[7,11]",
    [`${name}: the entry guarded, the own-map files left to the compiler`]: JSON.stringify(plugin.result?.layers) === "[0,0,1]",
  });
}

// Strictly typed configs take the plugin as it is, with no type assertions.
writeFileSync(join(app, "vite7.config.ts"), 'import { defineConfig } from "vite";\nimport { structObservations } from "@struct-ai/sdk/vite";\nexport default defineConfig({ plugins: [structObservations()] });\n');
writeFileSync(join(app, "vite8.config.ts"), 'import { defineConfig } from "vite8";\nimport { structObservations } from "@struct-ai/sdk/vite";\nexport default defineConfig({ plugins: [structObservations()] });\n');
writeFileSync(join(app, "rollup.config.ts"), 'import type { RollupOptions } from "rollup";\nimport { structObservations } from "@struct-ai/sdk/vite";\nconst config: RollupOptions = { input: "src/server.ts", plugins: [structObservations()] };\nexport default config;\n');
for (const config of ["vite7.config.ts", "vite8.config.ts", "rollup.config.ts"]) {
  let output = "";
  try {
    execFileSync(process.execPath, [join(app, "node_modules/typescript/bin/tsc"), "--noEmit", "--strict", "--skipLibCheck", "--module", "nodenext", "--moduleResolution", "nodenext", "--target", "es2022", "--types", "node", config], { cwd: app, encoding: "utf8" });
  } catch (error) {
    output = String(error.stdout) || String(error);
  }
  if (output) log(`tsc ${config}: ${output.slice(0, 1000)}`);
  checks[`${config}: tsc --strict accepts plugins: [structObservations()]`] = output === "";
}
// The browser build of the same code gets nothing.
packageJson("module");
writeFileSync(join(app, "src", "client.ts"), 'import { plan } from "./planner.ts";\n(globalThis as any).plan = plan;\n');
writeFileSync(join(app, "index.html"), '<script type="module" src="/src/client.ts"></script>');
for (const [vite, label] of [
  ["vite", "Vite 7"],
  ["vite8", "Vite 8"],
]) {
  writeFileSync(join(app, "client.mjs"), `import { build } from "${vite}";
import { structObservations } from "@struct-ai/sdk/vite";
await build({ configFile: false, logLevel: "warn", build: { outDir: "dist/client-${vite}", minify: false, emptyOutDir: true }, plugins: [structObservations()] });`);
  execFileSync(process.execPath, ["client.mjs"], { cwd: app, stdio: "inherit" });
  const assets = join(app, `dist/client-${vite}/assets`);
  const clientText = readdirSync(assets).map((name) => readFileSync(join(assets, name), "utf8")).join("\n");
  log(`\n=== ${label} browser build: ${clientText.length} bytes`);
  checks[`${label} browser build: no guards`] = clientText.includes("function plan") && !clientText.includes("struct.observations.runtime/1");
}

// preserveFileTracing modes through @struct-ai/sdk/vite (Vite 7, Vite 8, and plain Rollup):
// omitted, false, true, 'function', and 'file'.
writeFileTracingFixture(app);
writeFileSync(
  join(app, "ft-smoke.mjs"),
  `import { build as buildVite7 } from "vite";
import { build as buildVite8 } from "vite8";
import { rollup } from "rollup";
import { structObservations } from "@struct-ai/sdk/vite";
const modes = ${JSON.stringify(FILE_TRACING_MODES)};
${FAKE_RUNTIME_RUNNER_SNIPPET}
const runners = [
  {
    tool: "vite7",
    async build(label, opts) {
      const outDir = "dist/ft-vite7-" + label;
      await buildVite7({ configFile: false, logLevel: "silent", build: { ssr: "src/ft-probe.js", outDir, minify: false, emptyOutDir: true }, plugins: [structObservations(opts)] });
      return "./" + outDir + "/ft-probe.js";
    },
  },
  {
    tool: "vite8",
    async build(label, opts) {
      const outDir = "dist/ft-vite8-" + label;
      await buildVite8({ configFile: false, logLevel: "silent", build: { ssr: "src/ft-probe.js", outDir, minify: false, emptyOutDir: true }, plugins: [structObservations(opts)] });
      return "./" + outDir + "/ft-probe.js";
    },
  },
  {
    tool: "rollup",
    async build(label, opts) {
      const file = "dist/ft-rollup-" + label + ".js";
      const bundle = await rollup({ input: "src/ft-probe.js", external: ["node:fs"], onwarn: () => {}, plugins: [structObservations(opts)] });
      await bundle.write({ file, format: "es" });
      await bundle.close();
      return "./" + file;
    },
  },
];
const out = [];
for (const runner of runners) {
  for (const { label, opts } of modes) {
    const entry = await runner.build(label, opts);
    out.push({ tool: runner.tool, label, ...(await runProbe(entry, runner.tool + "-" + label)) });
  }
}
console.log("FT " + JSON.stringify(out));
`
);
const ftOut = execFileSync(process.execPath, ["ft-smoke.mjs"], { cwd: app, encoding: "utf8" });
const ftResults = JSON.parse(ftOut.split("\n").find((text) => text.startsWith("FT ")).slice(3));
log(`\n=== preserveFileTracing modes via @struct-ai/sdk/vite (Node ${process.versions.node})`);
for (const r of ftResults) {
  log(`  ${r.tool} ${r.label}: ${JSON.stringify({ values: r.values, guards: r.guards, calls: r.calls })}`);
}
recordFileTracingChecks(checks, "vite", ftResults);
close();
log("");
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
process.exit(Object.values(checks).every(Boolean) ? 0 : 1);
