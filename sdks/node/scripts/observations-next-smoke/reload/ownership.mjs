// Who keeps what alive in the lazy registry, with no runtime installed.
//
// 1. The first module to load creates the registry. Its guarded export closes
//    over a large array. After its exports are dropped, its record and the array
//    must be collected, the heap must come back near the baseline, and a later
//    module that is still in use must capture exactly once after adoption.
// 2. Modules with no guarded function (only a generator, or only two functions
//    sharing a symbol) keep their skip reasons, as plain data, across GC, and
//    behave as written.
// 3. Replacing those modules at the same module IDs with ordinary functions
//    clears their skip reasons, and each replacement captures exactly once.
//
// Run with: node --expose-gc reload/ownership.mjs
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
const dir = mkdtempSync(path.join(tmpdir(), 'struct-ownership-'));
const key = Symbol.for('struct.observations.runtime/1');

/** Transforms once; each call of the result loads a fresh copy of the module. */
function loader(name, source) {
  const file = path.join(dir, name);
  const result = transform(source, { filename: file, packageName: 'own', pathInPackage: name });
  if ('unchanged' in result) throw new Error(`${name} unchanged: ${result.reason}`);
  const script = new vm.Script(`(function (exports, require, module) {${result.code}\n})`, {
    filename: file,
  });
  return () => {
    const module = { exports: {} };
    script.runInThisContext()(module.exports, undefined, module);
    return module.exports;
  };
}

const settle = async () => {
  for (let i = 0; i < 3; i++) {
    await new Promise((resolve) => setTimeout(resolve, 0));
    globalThis.gc();
  }
};
const heapMB = () => Math.round(process.memoryUsage().heapUsed / 1e5) / 10;

const loadFirst = loader(
  'first.cjs',
  "'use strict';\nconst payload = new Array(4000000).fill(7);\nfunction first(x) {\n  return payload.length + x;\n}\nmodule.exports = { first };\n"
);
const loadLater = loader(
  'later.cjs',
  "'use strict';\nfunction later(x) {\n  return x * 5;\n}\nmodule.exports = { later };\n"
);
const loadFiller = loader(
  'filler.cjs',
  "'use strict';\nfunction filler() {\n  return 0;\n}\nmodule.exports = { filler };\n"
);
const loadGenerator = loader(
  'generator.cjs',
  "'use strict';\nfunction* gen() {\n  yield 1;\n}\nmodule.exports = { gen };\n"
);
const loadAmbiguous = loader(
  'ambiguous.cjs',
  "'use strict';\nlet handler = function () {\n  return 1;\n};\nhandler = function () {\n  return 2;\n};\nmodule.exports = { handler };\n"
);

const report = { node: process.version };

// 1. The first module, its payload, and a later module still in use.
await settle();
report.heapBaselineMB = heapMB();
let first = loadFirst();
report.firstValue = first.first(1);
const later = loadLater();
await settle();
report.heapWithFirstLoadedMB = heapMB();
first = null;
await settle();
report.heapAfterReleasingFirstMB = heapMB();
// Fill up to a compaction step; fillers loaded here are released at once.
const registry = globalThis[key];
let fillers = 0;
while (registry.modules.length % REGISTRY_COMPACT_EVERY !== REGISTRY_COMPACT_EVERY - 1) {
  loadFiller();
  fillers++;
}
await settle();
loadFiller(); // this push reaches the step and compacts
fillers++;
await settle();
const ids = registry.modules.map((ref) => ref.deref()?.id ?? '(gone)');
report.fillersLoaded = fillers;
report.entriesAfterCompaction = ids.length;
report.firstRecordStillListed = ids.includes('own/first.cjs');
report.laterRecordStillListed = ids.includes('own/later.cjs');
report.heapAfterCompactionMB = heapMB();

// 2. Modules with no guarded function, kept in use across GC.
let generator = loadGenerator();
let ambiguous = loadAmbiguous();
await settle();
report.generatorValues = [...generator.gen()];
report.ambiguousValue = ambiguous.handler();
report.skipped = Object.fromEntries(
  Object.entries(registry.skipped).map(([id, entry]) => [
    id,
    entry.skipped.map((s) => `${s.symbol}:${s.reason}:${s.detail}`),
  ])
);

// 3. Replace both at the same module IDs with ordinary functions, drop the old
//    copies, and check no stale skip reason is left.
const loadGeneratorReplacement = loader(
  'generator.cjs',
  "'use strict';\nfunction gen() {\n  return 'gen-replaced';\n}\nmodule.exports = { gen };\n"
);
const loadAmbiguousReplacement = loader(
  'ambiguous.cjs',
  "'use strict';\nfunction handler() {\n  return 'handler-replaced';\n}\nmodule.exports = { handler };\n"
);
const generatorReplaced = loadGeneratorReplacement();
const ambiguousReplaced = loadAmbiguousReplacement();
// Drop the old copies themselves, so nothing here keeps them alive across GC.
generator = null;
ambiguous = null;
await settle();
report.skippedAfterReplacement = Object.keys(registry.skipped);

// Adoption: what the runtime does on install. Weak entries are dereferenced;
// a direct record (no WeakRef) is used as it is.
const calls = [];
let token = 0;
for (const entry of registry.modules) {
  const record = typeof entry?.deref === 'function' ? entry.deref() : entry;
  if (!record) continue;
  record.enter = (slot, _self, args) => {
    calls.push({ type: 'enter', symbol: record.sites[slot].symbol, args });
    return ++token;
  };
  record.exit = (t, kind, value) => calls.push({ type: 'exit', token: t, kind, value });
  record.slots.fill(1);
}
report.laterValue = later.later(2);
report.generatorReplacedValue = generatorReplaced.gen();
report.ambiguousReplacedValue = ambiguousReplaced.handler();
report.callsAfterAdoption = calls;
console.log(JSON.stringify(report, null, 2));
