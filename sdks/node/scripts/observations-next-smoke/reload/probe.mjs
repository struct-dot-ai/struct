// Reloads one transformed CommonJS module many times with no runtime installed,
// dropping each copy, and checks the lazy registry and the heap level off. Then a
// runtime adopts the registry and the one copy still in use captures exactly once.
// Run with: node --expose-gc reload/probe.mjs
//
// Each reload runs the module through a fresh CommonJS wrapper, as a bundler's
// module replacement does. (Node's own `require` keeps every loaded copy in its
// parent's `children`, so deleting `require.cache` alone would never free one.)
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import * as vm from 'node:vm';

if (typeof globalThis.gc !== 'function') throw new Error('run with --expose-gc');
const here = path.dirname(fileURLToPath(import.meta.url));
const { REGISTRY_COMPACT_EVERY, transform } = await import(
  pathToFileURL(path.join(here, '../../../dist/esm/observations/transform/index.js')).href
);

const file = path.join(mkdtempSync(path.join(tmpdir(), 'struct-reload-')), 'mod.cjs');
const source =
  "'use strict';\nfunction work(x) {\n  return x * 3;\n}\nmodule.exports = { work };\n";
const result = transform(source, {
  filename: file,
  packageName: 'reload',
  pathInPackage: 'mod.cjs',
});
if ('unchanged' in result) throw new Error(`unchanged: ${result.reason}`);
const script = new vm.Script(`(function (exports, require, module) {${result.code}\n})`, {
  filename: file,
});
const load = () => {
  const module = { exports: {} };
  script.runInThisContext()(module.exports, undefined, module);
  return module.exports;
};

const key = Symbol.for('struct.observations.runtime/1');
const settle = async () => {
  await new Promise((resolve) => setTimeout(resolve, 0));
  globalThis.gc();
  await new Promise((resolve) => setTimeout(resolve, 0));
  globalThis.gc();
};

const kept = load();
const samples = [];
const LOADS = 20_000;
for (let i = 1; i <= LOADS; i++) {
  load().work(1);
  if (i % 4000 === 0) {
    await settle();
    const modules = globalThis[key].modules;
    samples.push({
      loads: i,
      registryEntries: modules.length,
      liveRecords: modules.filter((ref) => ref.deref() !== undefined).length,
      heapUsedMB: Math.round(process.memoryUsage().heapUsed / 1e5) / 10,
    });
  }
}

// What the runtime does on install: adopt live records, attach enter/exit, bind.
const calls = [];
let token = 0;
for (const ref of globalThis[key].modules) {
  const record = ref.deref();
  if (!record) continue;
  record.enter = (slot, _self, args) => {
    calls.push({ type: 'enter', symbol: record.sites[slot].symbol, args });
    return ++token;
  };
  record.exit = (t, kind, value) => calls.push({ type: 'exit', token: t, kind, value });
  record.slots.fill(1);
}
const value = kept.work(2);
console.log(
  JSON.stringify(
    {
      node: process.version,
      compactEvery: REGISTRY_COMPACT_EVERY,
      samples,
      keptCallValue: value,
      callsAfterAdoption: calls,
    },
    null,
    2
  )
);
