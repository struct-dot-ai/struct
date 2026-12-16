#!/usr/bin/env node
// Post-build command smoke check for Observations: packs @struct-ai/sdk, installs the tarball and
// TypeScript in two throwaway Node services (tsc to CommonJS, and to ES modules), runs
// `npx struct-sdk transform dist` after tsc, and runs `node dist/server.js` with no load hook
// against the local stand-in for Struct's API and ingest, which serves definitions compiled with the
// real SIL compiler. For each service it checks that:
//
// - the command guards the compiled files, and a second run changes nothing;
// - an esbuild bundle in the same folder is left unchanged with a message naming the bundler plugin;
// - after configuration arrives, a guarded call under an active trace context delivers the event
//   and the span, read back with the codec, with the right values and trace IDs;
// - values match the unguarded build, and a thrown error's stack position, with
//   --enable-source-maps, maps to the same TypeScript line and column;
// - each guarded file holds the load hook's code and map for the same compiled file, except that
//   it records the file's path inside its package (the hook records the absolute path) and names
//   the map by the file's base name and its sources relative to the file instead of by absolute
//   URL, so no path of the build folder is left in it.
//
// Then, in a package with no "type", it runs the command over plain JavaScript Node reads as an ES
// module by syntax alone (top-level `await`; a top-level `const require`) and a sloppy CommonJS
// file, and over tsc output whose maps name sources through `sourceRoot` (absolute and relative)
// or with `#`, `?` and `%` in file names, CommonJS and ES modules. It checks the load hook's
// code, values, and stack positions in place and after the tree is copied elsewhere and the
// original removed.
//
// Needs: `npm --prefix sdks/node run build`, Node 22.15+ (no load hook is used), npm
// registry access, and Rust (the codec and compiler run through the `node_fixtures` example).
//   node sdks/node/scripts/observations-post-build-smoke/run.mjs
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, isAbsolute, join, relative, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { decode as decodeMappings } from "@jridgewell/sourcemap-codec";
import ts from "typescript";

import { startStandIn } from "../observations-smoke-support.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const sdk = join(here, "..", "..");
const work = mkdtempSync(join(tmpdir(), "observations-post-build-smoke-"));
const SERVICE = "post-build-svc";
const ENVIRONMENT = "smoke";
const TRACE = "4bf92f3577b34da6a3ce929d0e0e4736";
const FORMATS = {
  cjs: { type: "commonjs", module: "commonjs", moduleResolution: "node10" },
  esm: { type: "module", module: "nodenext", moduleResolution: "nodenext" },
};
const log = (line) => console.log(line);

const definitions = Object.keys(FORMATS).flatMap((format) => [
  {
    observation: `obs_plan_event_${format}`,
    definition: {
      target: { module: `@acme/pb-${format}/dist/planner.js`, symbol: "plan" },
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" }, limit: { read: "args['limit']", type: "int" } },
      emit: { event: { name: `smoke.plan.${format}`, severity: "info", attributes: { "smoke.total": { field: "total" }, "smoke.limit": { field: "limit" } } } },
    },
  },
  {
    observation: `obs_plan_span_${format}`,
    definition: {
      target: { module: `@acme/pb-${format}/dist/planner.js`, symbol: "plan" },
      start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
      end: { events: ["return", "unwind"] },
      emit: { span: { name: `smoke.plan.${format}`, kind: "internal", parent: "current", attributes: { "smoke.limit": { field: "limit" } } } },
    },
  },
]);
const { api, batches, decode, close } = await startStandIn({ work, definitions, service: SERVICE, environment: ENVIRONMENT });

const tarball = join(work, JSON.parse(execFileSync("npm", ["pack", "--ignore-scripts", "--json", "--pack-destination", work], {
  cwd: sdk, encoding: "utf8", maxBuffer: 64 << 20,
}))[0].filename);
const esbuildVersion = JSON.parse(readFileSync(join(sdk, "package.json"), "utf8")).devDependencies.esbuild;
const PLANNER = "export function plan(limit: number): { total: number } {\n  return { total: limit * 2 };\n}\n\nexport function fail(n: number): never {\n  throw new Error(\"no plan for \" + n);\n}\n";
const SERVER = `import { context, trace, TraceFlags } from "@opentelemetry/api";
import { AsyncLocalStorageContextManager } from "@opentelemetry/context-async-hooks";
import { struct } from "@struct-ai/sdk";
import { plan, fail } from "./planner.js";

const api = process.env.SMOKE_API!;
context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable());
struct.init({ ingestKey: "sk-smoke", endpoint: api, apiUrl: api, serviceName: "${SERVICE}", environment: "${ENVIRONMENT}" });
const guarded = (fn: Function) => /\\.enter\\(\\)/.test(String(fn));
async function main() {
  const registry = (globalThis as any)[Symbol.for("struct.observations.runtime/1")];
  const anySlot = () => [...(registry?.owner?.modules ?? [])].some((m: any) => m.slots.some(Boolean));
  for (let i = 0; i < 200 && guarded(plan) && !anySlot(); i++) await new Promise((r) => setTimeout(r, 50));
  const configured = anySlot();
  const ids = [...(registry?.owner?.modules ?? [])].map((m: any) => m.id);
  const span = trace.setSpanContext(context.active(), { traceId: "${TRACE}", spanId: "00f067aa0ba902b7", traceFlags: TraceFlags.SAMPLED });
  const value = context.with(span, () => plan(21));
  let at = "";
  try { fail(3); } catch (e) { at = String((e as Error).stack).split("\\n")[1]!.trim(); }
  await struct.flush(2000);
  await struct.shutdown(2000);
  console.log("RESULT " + JSON.stringify({ configured, ids, value, guarded: guarded(plan), at }));
}
main();
`;

/** The guarded code and its appended inline map. */
function splitMap(text) {
  const at = text.lastIndexOf("\n//# sourceMappingURL=data:");
  const url = text.slice(at).trim().slice("//# sourceMappingURL=".length);
  return { code: text.slice(0, at), map: JSON.parse(Buffer.from(url.slice(url.indexOf(",") + 1), "base64").toString("utf8")) };
}

/**
 * Same code and map as the load hook's, with each source naming the same file once resolved as
 * Node resolves it (`sourceRoot` first; an absolute path as a path).
 */
function sameAsHook(file, ours, theirs) {
  const a = splitMap(ours);
  const b = splitMap(theirs);
  const where = (map) =>
    map.sources.map((s) => {
      const joined = (map.sourceRoot ?? "") + s;
      return isAbsolute(joined) ? joined : fileURLToPath(new URL(joined, pathToFileURL(file)));
    });
  // The hook records the absolute path; the command records the path inside the package, which
  // moves what follows it on its line.
  const real = realpathSync(file);
  const absolute = `file: ${JSON.stringify(real)}`;
  const recorded = `file: ${JSON.stringify(relative(packageRoot(real), real).split(sep).join("/"))}`;
  const at = b.code.indexOf(absolute);
  const line = b.code.slice(0, at).split("\n").length - 1;
  const column = at - (b.code.lastIndexOf("\n", at - 1) + 1);
  const moved = decodeMappings(b.map.mappings).map((segments, index) =>
    index !== line ? segments : segments.map(([generated, ...rest]) => [generated > column ? generated + recorded.length - absolute.length : generated, ...rest]),
  );
  const rest = (map) => JSON.stringify(Object.entries(map).filter(([key]) => !["file", "mappings", "sources", "sourceRoot"].includes(key)).sort());
  return (
    at !== -1 &&
    a.code === b.code.replace(absolute, recorded) &&
    !ours.includes(dirname(real)) &&
    a.map.file === basename(file) &&
    JSON.stringify(decodeMappings(a.map.mappings)) === JSON.stringify(moved) &&
    rest(a.map) === rest(b.map) &&
    JSON.stringify(where(a.map)) === JSON.stringify(where(b.map))
  );
}

function packageRoot(file) {
  let dir = dirname(file);
  while (!existsSync(join(dir, "package.json"))) dir = dirname(dir);
  return dir;
}

function runApp(app) {
  return new Promise((resolve) => {
    const proc = spawn(process.execPath, ["--enable-source-maps", "dist/server.js"], { cwd: app, env: { ...process.env, SMOKE_API: api }, timeout: 60_000, killSignal: "SIGKILL" });
    let stdout = "";
    let stderr = "";
    proc.stdout.on("data", (chunk) => (stdout += chunk));
    proc.stderr.on("data", (chunk) => (stderr += chunk));
    proc.on("close", (status) => {
      const line = stdout.split("\n").find((text) => text.startsWith("RESULT "));
      resolve({ status, stderr: stderr.trim(), result: line ? JSON.parse(line.slice(7)) : null });
    });
  });
}

function transformRun(app) {
  const run = spawnSync("npx", ["struct-sdk", "transform", "dist"], { cwd: app, encoding: "utf8" });
  return { status: run.status, stdout: run.stdout.trim(), stderr: run.stderr.trim() };
}

const checks = {};
for (const [format, f] of Object.entries(FORMATS)) {
  const app = join(work, `app-${format}`);
  mkdirSync(join(app, "src"), { recursive: true });
  writeFileSync(join(app, "package.json"), JSON.stringify({ name: `@acme/pb-${format}`, version: "0.0.0", private: true, type: f.type }));
  writeFileSync(join(app, "tsconfig.json"), JSON.stringify({ compilerOptions: { target: "es2022", module: f.module, moduleResolution: f.moduleResolution, outDir: "dist", rootDir: "src", sourceMap: true, strict: true, skipLibCheck: true } }));
  writeFileSync(join(app, "src", "planner.ts"), PLANNER);
  writeFileSync(join(app, "src", "server.ts"), SERVER);
  log(`app: ${app}`);
  execFileSync("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", tarball, "typescript@5", "@types/node@22", `esbuild@${esbuildVersion}`, "@opentelemetry/api@1", "@opentelemetry/context-async-hooks@2"], { cwd: app, stdio: "inherit" });
  execFileSync("npx", ["tsc", "-p", "."], { cwd: app, stdio: "inherit" });
  const compiled = readFileSync(join(app, "dist", "planner.js"), "utf8");
  const before = batches.length;
  const plain = await runApp(app);
  const plainBatches = batches.length - before;
  // An esbuild bundle next to the compiled files.
  execFileSync("npx", ["esbuild", "src/server.ts", "--bundle", `--format=${format}`, "--platform=node", "--sourcemap", "--external:@struct-ai/sdk", "--external:@opentelemetry/*", "--outfile=dist/bundle/app.js"], { cwd: app, stdio: "inherit" });
  const bundleBefore = readFileSync(join(app, "dist", "bundle", "app.js"), "utf8");
  const first = transformRun(app);
  const snapshot = () => readdirSync(join(app, "dist"), { recursive: true }).sort().map((name) => { try { return name + readFileSync(join(app, "dist", name), "utf8"); } catch { return name; } }).join("\n");
  const afterFirst = snapshot();
  const second = transformRun(app);
  const afterSecond = snapshot();
  const warnText = first.stderr;
  // The load hook's code for the same compiled file.
  const { createLoadHook } = await import(pathToFileURL(join(app, "node_modules", "@struct-ai", "sdk", "dist", "esm", "observations", "load-hook.js")).href);
  const plannerFile = join(app, "dist", "planner.js");
  const hookFormat = f.type === "module" ? "module" : "commonjs";
  const hooked = createLoadHook({ rootDir: app })(pathToFileURL(plannerFile).href, { format: hookFormat }, () => ({ format: hookFormat, source: compiled })).source;
  const guardedBefore = batches.length;
  const guarded = await runApp(app);
  const decoded = { events: [], spans: [] };
  batches.slice(guardedBefore).forEach((batch, index) => {
    const result = decode(batch.body, `${format}-${index}`);
    decoded.events.push(...(result.events ?? []));
    decoded.spans.push(...(result.spans ?? []));
  });
  log(`\n=== tsc ${format}`);
  log(`first run (exit ${first.status}): ${first.stdout}`);
  log(`second run (exit ${second.status}): ${second.stdout}`);
  log(`bundle warning: ${String(warnText).trim()}`);
  log(`plain:   ${JSON.stringify(plain.result)}`);
  log(`guarded: ${JSON.stringify(guarded.result)}`);
  log(`events: ${JSON.stringify(decoded.events.map((e) => ({ event: e.event, trace_id: e.trace_id, fields: e.fields })))}`);
  log(`spans: ${JSON.stringify(decoded.spans.map((s) => ({ trace_id: s.trace_id, parent: s.parent_span_id })))}`);
  if (guarded.stderr) log(`stderr: ${guarded.stderr.slice(0, 500)}`);
  Object.assign(checks, {
    [`${format}: both runs exit 0`]: plain.status === 0 && guarded.status === 0,
    [`${format}: the command guarded the compiled files`]: first.status === 0 && /^struct-sdk transform: 2 files guarded,/.test(first.stdout) && guarded.result?.guarded === true && plain.result?.guarded === false,
    [`${format}: a second run changes nothing`]: afterFirst === afterSecond && second.status === 0 && /0 files guarded, 2 already guarded, 0 with nothing to guard, 1 bundle left unchanged, 0 failed\./.test(second.stdout),
    [`${format}: the bundle is left unchanged with a message`]: readFileSync(join(app, "dist", "bundle", "app.js"), "utf8") === bundleBefore && /bundle\/app\.js unchanged: it looks like bundled output/.test(String(warnText)) && /@struct-ai\/sdk\/esbuild/.test(String(warnText)),
    [`${format}: the load hook's code and map`]: sameAsHook(plannerFile, readFileSync(plannerFile, "utf8"), hooked),
    [`${format}: configuration bound`]: guarded.result?.configured === true && guarded.result?.ids.includes(`@acme/pb-${format}/dist/planner.js`),
    [`${format}: event with values and trace`]: decoded.events.some((e) => e.event === `smoke.plan.${format}` && e.fields["smoke.total"]?.int === "42" && e.fields["smoke.limit"]?.int === "21" && e.trace_id === TRACE),
    [`${format}: span under the active trace`]: decoded.spans.some((s) => s.trace_id === TRACE && s.parent_span_id === "00f067aa0ba902b7"),
    [`${format}: nothing captured before the command ran`]: plainBatches === 0,
    [`${format}: same values`]: JSON.stringify(plain.result?.value) === JSON.stringify(guarded.result?.value),
    [`${format}: same mapped stack position`]: guarded.result?.at.includes("src/planner.ts:6:") && guarded.result?.at === plain.result?.at,
  });
}
// Compiled JavaScript with no package "type", maps whose sources need sourceRoot or URL escaping,
// and a build tree that moves after the command runs. Uses the CommonJS service's install.
const RUNNER = (pre, post) =>
  `${pre}function plan(limit) {\n  return { total: limit * 2 };\n}\nfunction fail(n) {\n  throw new Error("no plan for " + n);\n}\n${post}let at = "";\ntry {\n  fail(3);\n} catch (e) {\n  at = String(e.stack).split("\\n")[1].trim();\n}\nconsole.log("RESULT " + JSON.stringify({ value: plan(21), guarded: /\\.enter\\(\\)/.test(String(plan)), at }));\n`;
const MAPPED = `export function plan(limit: number): { total: number } {\n  return { total: limit * 2 };\n}\n\nexport function fail(n: number): never {\n  throw new Error("no plan for " + n);\n}\n\nlet at = "";\ntry {\n  fail(3);\n} catch (e) {\n  at = String((e as Error).stack).split("\\n")[1]!.trim();\n}\nconsole.log("RESULT " + JSON.stringify({ value: plan(21), guarded: /\\.enter\\(\\)/.test(String(plan)), at }));\n`;
const files = join(work, "app-files");
const put = (name, text) => {
  mkdirSync(dirname(join(files, name)), { recursive: true });
  writeFileSync(join(files, name), text);
};
/** Compiles MAPPED from src/<name>.ts to dist/<dir>/<name>.js; `map` shapes the source map. */
function compile(dir, name, esm, map) {
  const source = join(files, "src", `${name}.ts`);
  put(`src/${name}.ts`, MAPPED);
  const out = join(files, "dist", dir, `${name}.js`);
  const result = ts.transpileModule(MAPPED, { fileName: source, compilerOptions: { module: esm ? ts.ModuleKind.ESNext : ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, strict: true, sourceMap: true } });
  const parsed = JSON.parse(result.sourceMapText);
  const reference = map(parsed, source, out);
  put(`dist/${dir}/${name}.js`, result.outputText.replace(/\/\/# sourceMappingURL=.*$/m, `//# sourceMappingURL=${reference}`));
}
const inline = (parsed) => `data:application/json;base64,${Buffer.from(JSON.stringify(parsed)).toString("base64")}`;
put("package.json", JSON.stringify({ name: "@acme/pb-files", version: "0.0.0", private: true }));
put("dist/detect/tla.js", RUNNER("", "const ready = await Promise.resolve(true);\n"));
put("dist/detect/wrapper.js", RUNNER("const require = (id) => id;\n", ""));
put("dist/detect/nested.js", RUNNER("function local() {\n  const require = (id) => id;\n  return require;\n}\n", ""));
compile("roots", "absolute", false, (parsed, source) => inline({ ...parsed, sourceRoot: `${dirname(source)}/`, sources: ["absolute.ts"] }));
compile("roots", "relative", false, (parsed) => inline({ ...parsed, sourceRoot: "../../src/", sources: ["relative.ts"] }));
const ODD = "we#ird?na%me";
for (const [dir, esm] of [["odd-cjs", false], ["odd-esm", true]]) {
  put(`dist/${dir}/package.json`, JSON.stringify({ name: `@acme/pb-${dir}`, private: true, type: esm ? "module" : "commonjs" }));
  compile(dir, ODD, esm, (parsed, source, out) => {
    writeFileSync(`${out}.map`, JSON.stringify({ ...parsed, sources: [source] }));
    return `${encodeURIComponent(ODD)}.js.map`;
  });
}
symlinkSync(join(work, "app-cjs", "node_modules"), join(files, "node_modules"), "dir");
const FIXTURES = {
  "top-level await, no package type": { file: "dist/detect/tla.js", format: "module" },
  "top-level const require, no package type": { file: "dist/detect/wrapper.js", format: "module" },
  "nested const require (sloppy CommonJS)": { file: "dist/detect/nested.js", format: null },
  "inline map, absolute sourceRoot": { file: "dist/roots/absolute.js", format: "commonjs", source: "src/absolute.ts" },
  "inline map, relative sourceRoot": { file: "dist/roots/relative.js", format: "commonjs", source: "src/relative.ts" },
  [`CommonJS ${ODD}`]: { file: `dist/odd-cjs/${ODD}.js`, format: "commonjs", source: `src/${ODD}.ts` },
  [`ES module ${ODD}`]: { file: `dist/odd-esm/${ODD}.js`, format: "module", source: `src/${ODD}.ts` },
};
const runFile = (root, file) => {
  const child = spawnSync(process.execPath, ["--enable-source-maps", join(root, file)], { cwd: root, encoding: "utf8", timeout: 60_000 });
  const line = child.stdout.split("\n").find((text) => text.startsWith("RESULT "));
  return { status: child.status, stderr: child.stderr.trim(), result: line ? JSON.parse(line.slice(7)) : null };
};
const plainFiles = join(work, "app-files-plain");
cpSync(files, plainFiles, { recursive: true, dereference: false });
const originals = Object.fromEntries(Object.values(FIXTURES).map(({ file }) => [file, readFileSync(join(files, file), "utf8")]));
const filesRun = transformRun(files);
const { createLoadHook: hookFor } = await import(pathToFileURL(join(work, "app-cjs", "node_modules", "@struct-ai", "sdk", "dist", "esm", "observations", "load-hook.js")).href);
const inPlace = Object.fromEntries(Object.values(FIXTURES).map(({ file }) => [file, runFile(files, file)]));
const transformed = Object.fromEntries(Object.values(FIXTURES).map(({ file }) => [file, readFileSync(join(files, file), "utf8")]));
// The load hook's code for each original file, with the format Node gives it.
const hookedFiles = Object.fromEntries(
  Object.values(FIXTURES)
    .filter(({ format }) => format)
    .map(({ file, format }) => [file, hookFor({ rootDir: files })(pathToFileURL(join(files, file)).href, { format }, () => ({ format, source: originals[file] })).source]),
);
const sameFiles = Object.fromEntries(Object.keys(hookedFiles).map((file) => [file, sameAsHook(join(files, file), transformed[file], hookedFiles[file])]));
const movedFiles = join(work, "app-files-moved");
cpSync(files, movedFiles, { recursive: true });
rmSync(files, { recursive: true });
log(`\n=== compiled files (${filesRun.stdout})`);
if (filesRun.stderr) log(`warnings: ${filesRun.stderr}`);
for (const [name, { file, format, source }] of Object.entries(FIXTURES)) {
  const guarded = format !== null;
  const plain = runFile(plainFiles, file);
  const moved = runFile(movedFiles, file);
  const here = inPlace[file];
  log(`${name}: plain ${JSON.stringify(plain.result)} | in place ${JSON.stringify(here.result)} | moved ${JSON.stringify(moved.result)}`);
  // Positions match the build without guards, with the tree's folder in place of the old one
  // (as a URL or a path: Node prints a mapped ES module frame by path).
  const position = (run, ...roots) =>
    roots.reduce((at, rootDir) => at?.replaceAll(pathToFileURL(rootDir).href, "ROOT").replaceAll(rootDir, "ROOT"), run.result?.at);
  const baseline = position(plain, plainFiles, files);
  Object.assign(checks, {
    [`${name}: all runs exit 0`]: plain.status === 0 && here.status === 0 && moved.status === 0,
    [`${name}: ${guarded ? "guarded" : "left unchanged"}`]: guarded ? here.result?.guarded === true && plain.result?.guarded === false : transformed[file] === originals[file] && here.result?.guarded === false,
    [`${name}: same values`]: JSON.stringify(plain.result?.value) === JSON.stringify(here.result?.value) && JSON.stringify(here.result?.value) === JSON.stringify(moved.result?.value),
    [`${name}: same mapped stack position, before and after the move`]: position(here, files) === baseline && position(moved, movedFiles) === baseline && (!source || (moved.result?.at.includes(join(movedFiles, source)) ?? false)),
    ...(guarded ? { [`${name}: the load hook's code and map`]: sameFiles[file] } : {}),
  });
}
close();
log("");
for (const [name, ok] of Object.entries(checks)) log(`${ok ? "PASS" : "FAIL"} ${name}`);
process.exit(Object.values(checks).every(Boolean) ? 0 : 1);
