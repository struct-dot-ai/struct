// Runs fixtures through the built loader (`@struct-ai/sdk/observations/webpack-loader`
// as the smoke app installed it), the same function webpack calls:
// - a TypeScript enum whose initializer requires `@temporalio/workflow` (must pass
//   through), and an ordinary enum as a control (must keep its guarded function);
// - destructuring defaults and parameter defaults, absent and supplied, run
//   original and guarded, then a runtime adopts the lazy registry;
// - loader options that throw hostile values (an Error whose `message` getter
//   throws, an object whose string conversion throws): the loader must not
//   throw, and must call back once with the original source, map and metadata.
// Usage: node loader/probe.mjs <app-dir-with-node_modules>
import { mkdirSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';

const app = path.resolve(process.argv[2]);
const require = createRequire(path.join(app, 'package.json'));
const loaded = require('@struct-ai/sdk/observations/webpack-loader');
const loader = typeof loaded === 'function' ? loaded : loaded.default;

const dir = path.join(app, 'loader-fixtures');
mkdirSync(dir, { recursive: true });
writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ name: 'fixtures' }));

function runLoader(name, source, opts = {}) {
  const file = path.join(dir, name);
  writeFileSync(file, source);
  const results = [];
  loader.call(
    {
      resourcePath: file,
      rootContext: app,
      getOptions: () => opts,
      addDependency() {},
      addMissingDependency() {},
      callback: (...args) => results.push(args),
    },
    source
  );
  const code = String(results[0][1]);
  return {
    code,
    guarded: code.includes('struct.observations.runtime/1'),
    sites: [...code.matchAll(/"symbol":"([^"]+)"/g)].map((match) => match[1]),
  };
}

async function load(name, source, opts = {}) {
  const guarded = runLoader(name, source, opts);
  const base = name.replace(/\.mjs$/, '');
  writeFileSync(path.join(dir, `${base}.original.mjs`), source);
  writeFileSync(path.join(dir, `${base}.guarded.mjs`), guarded.code);
  return {
    sites: guarded.sites,
    original: await import(pathToFileURL(path.join(dir, `${base}.original.mjs`)).href),
    transformed: await import(pathToFileURL(path.join(dir, `${base}.guarded.mjs`)).href),
  };
}

const report = { node: process.version };

const workflow = runLoader(
  'enum-workflow.ts',
  "enum E { A = require('@temporalio/workflow') ? 1 : 0 }\nexport function run() {\n  return E.A;\n}\n"
);
const control = runLoader(
  'enum-control.ts',
  'enum E { A = 1, B = A + 1 }\nexport function run() {\n  return E.B;\n}\n'
);
report.enumWorkflow = { guarded: workflow.guarded, sites: workflow.sites };
report.enumControl = { guarded: control.guarded, sites: control.sites };

const destructuring = await load(
  'destructuring.mjs',
  [
    'const options = {};',
    'export const { handler = () => 1 } = options;',
    'export const { source: aliased = () => 2 } = options;',
    'export const supplied = () => 9;',
    'export const { handler: kept = () => 4 } = { handler: supplied };',
    '',
  ].join('\n')
);
const parameters = await load(
  'parameters.mjs',
  [
    'export const order = [];',
    'export function run(handler = () => 1) { return handler(); }',
    'export function viaObject({ cb = () => 2 } = {}) { return cb(); }',
    'export function viaArray([first = () => 3] = []) { return first(); }',
    "export function ordered(a = order.push('a-default'), b = () => order.push('b-called')) { order.push('body'); return [a, b()]; }",
    '',
  ].join('\n')
);
const d = destructuring.transformed;
const p = parameters.transformed;
const supplied = () => 9;
report.destructuringSites = destructuring.sites;
report.parameterSites = parameters.sites;
report.destructuringOriginal = [
  destructuring.original.handler(),
  destructuring.original.aliased(),
  destructuring.original.kept(),
];
report.destructuringGuarded = [d.handler(), d.aliased(), d.kept()];
report.destructuringSuppliedKeepsIdentity = d.kept === d.supplied;
report.parametersOriginal = [
  parameters.original.run(),
  parameters.original.viaObject(),
  parameters.original.viaArray(),
  parameters.original.run(supplied),
  parameters.original.ordered(),
];
report.parametersOriginalOrder = [...parameters.original.order];

const calls = [];
let token = 0;
for (const entry of globalThis[Symbol.for('struct.observations.runtime/1')].modules) {
  const record = typeof entry?.deref === 'function' ? entry.deref() : entry;
  if (!record) continue;
  record.enter = (slot, _self, args) => {
    calls.push(`enter ${record.sites[slot].symbol}`);
    return ++token;
  };
  record.exit = (t, kind, value) => calls.push(`exit ${t} kind ${kind} value ${value}`);
  record.slots.fill(1);
}
report.destructuringAfterAdoption = [d.handler(), d.aliased(), d.kept()];
report.destructuringCalls = calls.splice(0);
report.parametersAfterAdoption = [p.run(), p.viaObject(), p.viaArray(), p.run(supplied)];
report.parameterCalls = calls.splice(0);
report.orderedAfterAdoption = p.ordered();
report.parametersGuardedOrder = [...p.order];

// Workflow loads spelled other ways, each beside a named function, through the
// built loader with an incoming map and metadata; an ordinary package as control.
report.workflowLoads = [
  [
    'template require',
    'workflow-template-require.ts',
    'const wf = require(`@temporalio/workflow`);\nexport function f() {\n  return wf;\n}\n',
  ],
  [
    'template import()',
    'workflow-template-import.ts',
    'export async function f() {\n  return import(`@temporalio/workflow`);\n}\n',
  ],
  [
    'TypeScript-wrapped require',
    'workflow-wrapped-require.ts',
    "const wf = require('@temporalio/workflow' as string);\nexport function f() {\n  return wf;\n}\n",
  ],
  [
    'ordinary package (control)',
    'ordinary-template-require.ts',
    'const p = require(`node:path`);\nexport function f() {\n  return p;\n}\n',
  ],
].map(([name, file, source]) => {
  const full = path.join(dir, file);
  writeFileSync(full, source);
  const map = { version: 3, sources: [file], names: [], mappings: '' };
  const meta = { meta: true };
  const results = [];
  loader.call(
    {
      resourcePath: full,
      rootContext: app,
      getOptions: () => ({}),
      addDependency() {},
      addMissingDependency() {},
      callback: (...args) => results.push(args),
    },
    source,
    map,
    meta
  );
  const code = String(results[0]?.[1]);
  return {
    name,
    callbacks: results.length,
    errorArgument: results[0]?.[0],
    guarded: code.includes('struct.observations.runtime/1'),
    sites: [...code.matchAll(/"symbol":"([^"]+)"/g)].map((match) => match[1]),
    sameSource: results[0]?.[1] === source,
    sameMap: results[0]?.[2] === map,
    sameMeta: results[0]?.[3] === meta,
  };
});

function hostileError() {
  const error = new Error('hidden');
  Object.defineProperty(error, 'message', {
    get() {
      throw new Error('message getter');
    },
  });
  return error;
}
const hostileObject = {
  toString() {
    throw new Error('toString');
  },
  [Symbol.toPrimitive]() {
    throw new Error('toPrimitive');
  },
};
report.hostileOptions = [
  ['Error with a throwing message getter', hostileError],
  ['object with a throwing string conversion', () => hostileObject],
].map(([name, make]) => {
  const file = path.join(dir, 'hostile.ts');
  const source = 'export function f() {\n  return 1;\n}\n';
  writeFileSync(file, source);
  const map = { version: 3, sources: ['hostile.ts'], names: [], mappings: '' };
  const meta = { meta: true };
  const results = [];
  let escaped = null;
  try {
    loader.call(
      {
        resourcePath: file,
        rootContext: app,
        getOptions: () => {
          throw make();
        },
        callback: (...args) => results.push(args),
      },
      source,
      map,
      meta
    );
  } catch (error) {
    escaped = String(error?.constructor?.name);
  }
  return {
    name,
    escaped,
    callbacks: results.length,
    errorArgument: results[0]?.[0],
    sameSource: results[0]?.[1] === source,
    sameMap: results[0]?.[2] === map,
    sameMeta: results[0]?.[3] === meta,
  };
});
// Class expression self-name scope visible during heritage evaluation (Node 22 native execution,
// without SWC minifier rewriting the named class expression).
const heritageMod = await load(
  'heritage-self-name.mjs',
  [
    "import path from 'node:path';",
    'function heritageBase(getCb) {',
    '  return class Base {',
    '    invoke() { return getCb(); }',
    '  };',
    '}',
    'export function makeHeritageClass() {',
    '  const C = class path extends heritageBase(() => path.join()) {',
    "    static join() { return 'heritage-safe'; }",
    '  };',
    '  return new C().invoke();',
    '}',
    "export function genuinePath(name) { return path.join('data', name); }",
    '',
  ].join('\n'),
  { preserveFileTracing: 'function' }
);
const heritageOriginal = heritageMod.original.makeHeritageClass();
const heritageCalls = [];
const heritageKey = Symbol.for('struct.observations.runtime/1');
const prevRuntime = globalThis[heritageKey];
const reg = prevRuntime;
let heritageSites = [];
let heritageSkipped = [];
if (reg && Array.isArray(reg.modules)) {
  for (const ref of reg.modules) {
    const rec = typeof ref?.deref === 'function' ? ref.deref() : ref;
    if (rec?.id?.endsWith('heritage-self-name.mjs')) {
      heritageSites = rec.sites.map((s) => s.symbol);
      heritageSkipped = rec.skipped.map((s) => `${s.symbol}:${s.detail}`);
      rec.slots.fill(1);
      rec.enter = (slot) => {
        heritageCalls.push(['enter', rec.sites[slot].symbol]);
        return slot + 1;
      };
      rec.exit = (tok, kind, val) => {
        heritageCalls.push(['exit', rec.sites[tok - 1].symbol, kind, val]);
      };
    }
  }
}
const heritageGuarded = heritageMod.transformed.makeHeritageClass();
const heritageGenuine = heritageMod.transformed.genuinePath('sample.txt');
report.heritageSelfName = {
  sites: heritageSites,
  skipped: heritageSkipped,
  original: heritageOriginal,
  guarded: heritageGuarded,
  genuine: heritageGenuine,
  calls: heritageCalls,
};
if (
  heritageOriginal !== 'heritage-safe' ||
  heritageGuarded !== 'heritage-safe' ||
  heritageGenuine !== 'data/sample.txt' ||
  !heritageCalls.some(([t, s]) => t === 'enter' && s === 'makeHeritageClass') ||
  !heritageCalls.some(([t, s]) => t === 'enter' && s === 'makeHeritageClass.C.join') ||
  heritageSites.includes('genuinePath') ||
  !heritageSkipped.includes('genuinePath:file_tracing')
) {
  console.error('HERITAGE SELF-NAME CHECK FAILED:', report.heritageSelfName);
  process.exit(1);
}

// Hoisted body FunctionDeclaration replacing a parameter (Node 22 native execution).
const hoistedParamMod = await load(
  'hoisted-fn-param.mjs',
  [
    "import nodePath from 'node:path';",
    'export function replacedByHoistedFn(path = nodePath) {',
    '  function path() {}',
    "  path.join = () => 'mock';",
    '  return path.join();',
    '}',
    "export function defaultClosureKeepsParam(path = nodePath, cb = () => path.join('data', 'a')) {",
    '  function path() {}',
    '  void path;',
    '  return cb();',
    '}',
    '',
  ].join('\n'),
  { preserveFileTracing: 'function' }
);
const hoistedCalls = [];
let hoistedSites = [];
let hoistedSkipped = [];
if (reg && Array.isArray(reg.modules)) {
  for (const ref of reg.modules) {
    const rec = typeof ref?.deref === 'function' ? ref.deref() : ref;
    if (rec?.id?.endsWith('hoisted-fn-param.mjs')) {
      hoistedSites = rec.sites.map((s) => s.symbol);
      hoistedSkipped = rec.skipped.map((s) => `${s.symbol}:${s.detail}`);
      rec.slots.fill(1);
      rec.enter = (slot) => {
        hoistedCalls.push(['enter', rec.sites[slot].symbol]);
        return slot + 1;
      };
      rec.exit = (tok, kind, val) => {
        hoistedCalls.push(['exit', rec.sites[tok - 1].symbol, kind, val]);
      };
    }
  }
}
const hoistedSafeVal = hoistedParamMod.transformed.replacedByHoistedFn();
const hoistedClosureVal = hoistedParamMod.transformed.defaultClosureKeepsParam();
report.hoistedFnParam = {
  sites: hoistedSites,
  skipped: hoistedSkipped,
  safeVal: hoistedSafeVal,
  closureVal: hoistedClosureVal,
  calls: hoistedCalls,
};
if (
  hoistedSafeVal !== 'mock' ||
  hoistedClosureVal !== 'data/a' ||
  !hoistedCalls.some(([t, s]) => t === 'enter' && s === 'replacedByHoistedFn') ||
  !hoistedSkipped.includes('defaultClosureKeepsParam.cb:file_tracing')
) {
  console.error('HOISTED FN PARAM CHECK FAILED:', report.hoistedFnParam);
  process.exit(1);
}
console.log(JSON.stringify(report, null, 2));
