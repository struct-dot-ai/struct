// Runs two cyclic ES modules through the built transform, calls a hoisted
// function before its module header ran, then lets a runtime adopt the lazy
// registry and calls it again. Prints what happened as JSON.
import { mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const { transform } = await import(
  pathToFileURL(path.join(here, '../../../dist/esm/observations/transform/index.js')).href
);

const out = mkdtempSync(path.join(tmpdir(), 'struct-cycle-'));
for (const name of ['a.mjs', 'b.mjs']) {
  const file = path.join(out, name);
  const result = transform(readFileSync(path.join(here, name), 'utf8'), {
    filename: file,
    packageName: 'cycle',
    pathInPackage: name,
  });
  writeFileSync(
    file,
    'unchanged' in result ? readFileSync(path.join(here, name), 'utf8') : result.code
  );
  if ('unchanged' in result) console.log(JSON.stringify({ name, unchanged: result.reason }));
}

const key = Symbol.for('struct.observations.runtime/1');
const a = await import(pathToFileURL(path.join(out, 'a.mjs')).href);
const registry = globalThis[key];
// Entries are weak references to the module records.
const records = registry.modules.map((ref) => ref.deref()).filter(Boolean);
const calls = [];
const report = {
  node: process.version,
  valueComputedDuringCycle: a.fromB,
  registered: records.map((record) => ({
    id: record.id,
    sites: record.sites.map((s) => s.symbol),
    slots: [...record.slots],
  })),
};
report.dormantCall = a.aFn(3);
report.callsBeforeAdoption = calls.length;

// What the runtime does when it installs: adopt the records, then bind slots.
let token = 0;
for (const record of records) {
  record.enter = (slot, _self, args) => {
    calls.push({ type: 'enter', symbol: record.sites[slot].symbol, args });
    return ++token;
  };
  record.exit = (t, kind, value) => calls.push({ type: 'exit', token: t, kind, value });
  record.slots.fill(1);
}
report.observedCall = a.aFn(2);
report.callsAfterAdoption = calls;
console.log(JSON.stringify(report, null, 2));
