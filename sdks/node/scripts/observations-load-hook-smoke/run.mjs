#!/usr/bin/env node
// Smoke check for the Observations load-time entry (`--import @struct-ai/sdk/observations`)
// next to a compiling hook. See README.md. Needs the SDK built (dist/) and Node 22.22.3+,
// 24.13.1+ or 26.
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath } from 'node:url';

const SDK = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const sdkRequire = createRequire(path.join(SDK, 'package.json'));
// esbuild stands in for an app's compiler; tsx (a dev dependency) brings it.
const ESBUILD = createRequire(sdkRequire.resolve('tsx/package.json')).resolve('esbuild');
const esbuild = createRequire(import.meta.url)(ESBUILD);

const { encode } = sdkRequire('@jridgewell/sourcemap-codec');

// Annotated TypeScript in first-party .js files, returned by the compile hook as
// module-typescript or commonjs-typescript with an inline map 10 lines down in
// original-<name>.ts. Node strips the types after the hooks.
const TYPED = {
  'mod.js':
    'export function add(a: number, b: number): number { return a + b; }\n' +
    "export function boom(n: number): number { if (n > 0) throw new Error('typed boom'); return n; }\n",
  'strict.js':
    "'use strict';\nfunction g(n: number): number { return n * 3; }\nmodule.exports = { g };\n",
  'sloppy.js':
    'function f(helper: unknown) { function helper() {} return arguments[0] === helper; }\nmodule.exports = { f };\n',
};
const TYPED_MAPS = Object.fromEntries(
  Object.entries(TYPED).map(([name, text]) => [
    name,
    JSON.stringify({
      version: 3,
      names: [],
      sources: [`original-${name.replace('.js', '.ts')}`],
      mappings: encode(
        text
          .split('\n')
          .map((line, index) =>
            Array.from({ length: line.length + 1 }, (_, column) => [column, 0, index + 10, column])
          )
      ),
    }),
  ])
);

const APP = mkdtempSync(path.join(tmpdir(), 'observations-load-hook-smoke-'));
const write = (file, text) => {
  const full = path.join(APP, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
};

write('package.json', JSON.stringify({ name: 'smoke-app', type: 'module' }));
mkdirSync(path.join(APP, 'node_modules/@struct-ai'), { recursive: true });
symlinkSync(SDK, path.join(APP, 'node_modules/@struct-ai/sdk'));

// The compiling hook: JSX and TSX through esbuild, with an inline source map. It asks
// the rest of the chain for the source (with a format hint), so it works whether it is
// registered before or after Struct.
write(
  'compile-hook.mjs',
  `import { registerHooks, createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
const esbuild = createRequire(import.meta.url)(${JSON.stringify(ESBUILD)});
const TYPED_MAPS = ${JSON.stringify(TYPED_MAPS)};
registerHooks({
  load(url, context, nextLoad) {
    const typed = /\\/typed-js\\/([a-z]+\\.js)$/.exec(url);
    if (typed) {
      const format = typed[1] === 'mod.js' ? 'module-typescript' : 'commonjs-typescript';
      const loaded = nextLoad(url, { ...context, format });
      const text = typeof loaded.source === 'string' ? loaded.source : new TextDecoder().decode(loaded.source);
      const map = Buffer.from(TYPED_MAPS[typed[1]]).toString('base64');
      return { ...loaded, format, source: text + '//# sourceMappingURL=data:application/json;base64,' + map + '\\n' };
    }
    const match = /\\.(jsx|tsx)$/.exec(url);
    if (!match) return nextLoad(url, context);
    const loaded = nextLoad(url, { ...context, format: 'module' });
    const text = typeof loaded.source === 'string' ? loaded.source : new TextDecoder().decode(loaded.source);
    const { code } = esbuild.transformSync(text, {
      loader: match[1], format: 'esm', sourcemap: 'inline', sourcefile: fileURLToPath(url),
      jsx: 'transform', jsxFactory: 'h',
    });
    return { format: 'module', source: code, shortCircuit: true };
  },
});
`
);

write(
  'h.mjs',
  `export function h(tag, props, ...children) {
  return \`<\${tag}>\${children.join('')}</\${tag}>\`;
}
`
);
write(
  'components/widget.jsx',
  `import { h } from '../h.mjs';
export function Widget(props) {
  return <div className="widget">{props.name}</div>;
}
export function failWidget(reason) {
  throw new Error(\`widget: \${reason}\`);
}
`
);
write(
  'components/panel.tsx',
  `import { h } from '../h.mjs';
interface PanelProps { title: string; count: number }
export function Panel(props: PanelProps) {
  return <section>{props.title}:{props.count * 2}</section>;
}
export const failPanel = (n: number): never => { throw new Error(\`panel \${n}\`); };
`
);

for (const [name, text] of Object.entries(TYPED)) write(`typed-js/${name}`, text);

// Precompiled output whose maps point back at TypeScript: external maps in a nested
// folder (one with a sourceRoot), and an inline map, all with relative sources.
const LIB = `export function libAdd(a: number, b: number): number {
  return a + b;
}
export function libFail(code: string): never {
  throw new Error(\`lib \${code}\`);
}
export function libFailInline(code: string): never { throw new Error(\`lib inline \${code}\`); }
`;
write('src/lib.ts', LIB);
const external = esbuild.transformSync(LIB, {
  loader: 'ts',
  format: 'esm',
  sourcemap: 'external',
  sourcefile: 'lib.ts',
});
const baseMap = JSON.parse(external.map);
write('dist/lib.mjs', `${external.code}//# sourceMappingURL=maps/lib.mjs.map\n`);
write('dist/maps/lib.mjs.map', JSON.stringify({ ...baseMap, sources: ['../../src/lib.ts'] }));
write('dist/rooted.mjs', `${external.code}//# sourceMappingURL=maps/rooted.mjs.map\n`);
write(
  'dist/maps/rooted.mjs.map',
  JSON.stringify({ ...baseMap, sourceRoot: '../../src/', sources: ['lib.ts'] })
);
// Absolute source paths, one through an absolute sourceRoot, naming a file with '#'.
write('src/name#part.ts', LIB);
write('dist/absolute.mjs', `${external.code}//# sourceMappingURL=maps/absolute.mjs.map\n`);
write(
  'dist/maps/absolute.mjs.map',
  JSON.stringify({ ...baseMap, sources: [path.join(APP, 'src/name#part.ts')] })
);
write(
  'dist/absolute-root.mjs',
  `${external.code}//# sourceMappingURL=maps/absolute-root.mjs.map\n`
);
write(
  'dist/maps/absolute-root.mjs.map',
  JSON.stringify({
    ...baseMap,
    sourceRoot: `${path.join(APP, 'src')}${path.sep}`,
    sources: ['name#part.ts'],
  })
);
const inline = esbuild.transformSync(LIB, {
  loader: 'ts',
  format: 'esm',
  sourcemap: 'inline',
  sourcefile: '../src/lib.ts',
});
write('dist/inline.mjs', inline.code);

// A stand-in runtime with only the enter/exit seam: it adopts the records of modules
// loaded before it and turns every slot on.
write(
  'runtime.mjs',
  `export function adopt() {
  const registry = globalThis[Symbol.for('struct.observations.runtime/1')];
  const counts = {};
  // The lazy registry holds WeakRefs to module records.
  const records = (registry?.modules ?? []).map((r) => (typeof r?.deref === 'function' ? r.deref() : r));
  for (const record of records.filter(Boolean)) {
    // This stand-in is first-party code too; observing its own seam would recurse.
    if (record.id.endsWith('/runtime.mjs')) continue;
    const symbols = new Map();
    let next = 0;
    record.enter = (slot) => {
      const key = record.id.replace('smoke-app/', '') + '#' + record.sites[slot].symbol;
      counts[key] ??= { enter: 0, exit: 0 };
      counts[key].enter++;
      symbols.set(++next, key);
      return next;
    };
    record.exit = (token) => { counts[symbols.get(token)].exit++; };
    record.slots.fill(1);
  }
  return () => counts;
}
`
);
write(
  'main.mjs',
  `import { adopt } from './runtime.mjs';
import { Widget, failWidget } from './components/widget.jsx';
import { Panel, failPanel } from './components/panel.tsx';
import { libAdd, libFail, libFailInline } from './dist/lib.mjs';
import * as rooted from './dist/rooted.mjs';
import * as inline from './dist/inline.mjs';
import * as absolute from './dist/absolute.mjs';
import * as absoluteRoot from './dist/absolute-root.mjs';
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const typedMod = require('./typed-js/mod.js');
const typedStrict = require('./typed-js/strict.js');
const typedSloppy = require('./typed-js/sloppy.js');
const captures = adopt();
function attempt(fn, ...args) {
  try { return { value: fn(...args) }; } catch (error) {
    const frame = error.stack.split('\\n')[1].trim();
    return { error: error.message, at: /\\(?([^()\\s]+:\\d+:\\d+)\\)?$/.exec(frame)?.[1] };
  }
}
const results = {
  Widget: attempt(Widget, { name: 'w' }),
  failWidget: attempt(failWidget, 'x'),
  Panel: attempt(Panel, { title: 'p', count: 2 }),
  failPanel: attempt(failPanel, 3),
  libAdd: attempt(libAdd, 2, 3),
  libFail: attempt(libFail, 'a'),
  libFailInline: attempt(libFailInline, 'b'),
  rootedFail: attempt(rooted.libFail, 'c'),
  inlineFail: attempt(inline.libFailInline, 'd'),
  absoluteFail: attempt(absolute.libFailInline, 'e'),
  absoluteRootFail: attempt(absoluteRoot.libFail, 'f'),
  typedAdd: attempt(typedMod.add, 1, 2),
  typedBoom: attempt(typedMod.boom, 1),
  typedStrict: attempt(typedStrict.g, 2),
  typedSloppy: attempt(typedSloppy.f, null),
};
process.stdout.write('RESULT ' + JSON.stringify({ results, captures: captures() }) + '\\n');
failPanel(9);
`
);

function run(label, preloads) {
  const child = spawnSync(
    process.execPath,
    ['--enable-source-maps', ...preloads.flatMap((p) => ['--import', p]), 'main.mjs'],
    { cwd: APP, encoding: 'utf8', env: { ...process.env, NODE_OPTIONS: '' } }
  );
  const line = child.stdout.split('\n').find((text) => text.startsWith('RESULT '));
  const uncaught =
    child.stderr
      .split('\n')
      .find((text) => /^\s+at /.test(text))
      ?.trim() ?? null;
  return {
    label,
    status: child.status,
    uncaught,
    ...(line ? JSON.parse(line.slice('RESULT '.length)) : { results: null, captures: null }),
    stderr: child.stderr,
  };
}

const STRUCT = '@struct-ai/sdk/observations';
const baseline = run('compiler only', ['./compile-hook.mjs']);
const runs = [
  run('compiler, then Struct (Struct sees compiled output)', ['./compile-hook.mjs', STRUCT]),
  run('Struct, then compiler (Struct sees JSX/TSX source)', [STRUCT, './compile-hook.mjs']),
];
// The typed-js branch appends a fixed map and ignores the one Struct adds, so when it runs
// after Struct its map can't account for the guard: only the message is compared there.
// esbuild, for JSX and TSX, composes the incoming map, so those positions are compared.
const POSITION_UNCHECKED = { [runs[1].label]: ['typedBoom'] };

// Each called first-party function in this list should be captured once per call.
const CALLED = {
  'components/widget.jsx#Widget': 1,
  'components/widget.jsx#failWidget': 1,
  'components/panel.tsx#Panel': 1,
  'components/panel.tsx#failPanel': 1,
  'dist/lib.mjs#libAdd': 1,
  'dist/lib.mjs#libFail': 1,
  'dist/lib.mjs#libFailInline': 1,
  'dist/rooted.mjs#libFail': 1,
  'dist/inline.mjs#libFailInline': 1,
  'dist/absolute.mjs#libFailInline': 1,
  'dist/absolute-root.mjs#libFail': 1,
  'typed-js/mod.js#add': 1,
  'typed-js/mod.js#boom': 1,
  'typed-js/strict.js#g': 1,
  'h.mjs#h': 2,
};
// The stand-in must not observe itself, and sloppy CommonJS must stay unguarded.
const UNEXPECTED = /^(runtime\.mjs|typed-js\/sloppy\.js)#/;

console.log(`Node ${process.versions.node}, app ${APP}`);
console.log(`\n== ${baseline.label}: exit ${baseline.status}`);
console.log(JSON.stringify(baseline.results, null, 1));
console.log(`uncaught: ${baseline.uncaught}`);
let failed = baseline.results === null;
for (const current of runs) {
  const problems = [];
  if (current.status !== baseline.status)
    problems.push(`exit ${current.status} != ${baseline.status}`);
  if (current.uncaught !== baseline.uncaught) problems.push(`uncaught at ${current.uncaught}`);
  for (const [name, expected] of Object.entries(baseline.results ?? {})) {
    let actual = current.results?.[name];
    if (POSITION_UNCHECKED[current.label]?.includes(name) && actual && expected) {
      actual = { ...actual, at: expected.at };
      console.log(`NOTE ${current.label}: ${name} position not compared (fixed map after Struct)`);
    }
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
      problems.push(`${name}: ${JSON.stringify(actual)} != ${JSON.stringify(expected)}`);
    }
  }
  for (const [key, calls] of Object.entries(CALLED)) {
    const seen = current.captures?.[key];
    if (!seen || seen.enter !== calls || seen.exit !== calls) {
      problems.push(
        `capture ${key}: ${JSON.stringify(seen ?? null)}, expected ${calls} enter/exit`
      );
    }
  }
  for (const key of Object.keys(current.captures ?? {})) {
    if (UNEXPECTED.test(key)) problems.push(`capture ${key}: should not be guarded`);
  }
  console.log(`\n== ${current.label}: exit ${current.status}`);
  console.log(`captures: ${JSON.stringify(current.captures)}`);
  console.log(
    problems.length === 0
      ? 'OK: same values, errors, positions and exit status; one capture pair per call'
      : problems.map((p) => `MISMATCH ${p}`).join('\n')
  );
  if (problems.length > 0) failed = true;
}
if (!process.env.SMOKE_KEEP) rmSync(APP, { recursive: true, force: true });
process.exit(failed ? 1 : 0);
