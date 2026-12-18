import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

// package.json promises Node 18.0. Before 18.4, `node:fs/promises` has no `constants` export, so a
// module anywhere in the startup imports that names it stops the CLI before any command runs.
// These hooks give every importer a `node:fs/promises` without `constants`, as Node 18.0 does.
const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
const dir = mkdtempSync(join(tmpdir(), 'struct-node-floor-'));
after(() => rmSync(dir, { recursive: true, force: true }));

const shim = 'struct-test:fs-promises-before-18.4';
const hooks = join(dir, 'hooks.mjs');
writeFileSync(
  hooks,
  `import * as fsp from 'node:fs/promises';
const shim = ${JSON.stringify(shim)};
const names = Object.keys(fsp).filter((name) => name !== 'constants' && name !== 'default');
export async function resolve(specifier, context, next) {
  if ((specifier === 'node:fs/promises' || specifier === 'fs/promises') && context.parentURL !== shim) {
    return { url: shim, shortCircuit: true };
  }
  return next(specifier, context);
}
export async function load(url, context, next) {
  if (url !== shim) return next(url, context);
  const source = [
    "import * as fsp from 'node:fs/promises';",
    'const { constants, ...rest } = fsp.default;',
    'export default rest;',
    \`export const { \${names.join(', ')} } = fsp;\`,
  ].join('\\n');
  return { format: 'module', source, shortCircuit: true };
}
`
);
const register = join(dir, 'register.mjs');
writeFileSync(
  register,
  `import { register } from 'node:module';\nregister(${JSON.stringify(pathToFileURL(hooks).href)});\n`
);

function node(args) {
  return spawnSync(process.execPath, ['--import', pathToFileURL(register).href, ...args], {
    env: { ...process.env, HOME: dir, STRUCT_MODE: '', STRUCT_API_URL: '' },
    encoding: 'utf8',
  });
}

test('the shim hides constants the way Node 18.0 does', () => {
  const probe = node([
    '--input-type=module',
    '-e',
    "import fs, * as fsp from 'node:fs/promises'; console.log(typeof fsp.constants, typeof fs.constants, typeof fsp.open);",
  ]);
  assert.equal(probe.status, 0, probe.stderr);
  assert.equal(probe.stdout.trim(), 'undefined undefined function');
});

for (const args of [
  ['--mode', 'cloud', '--help'],
  ['--mode', 'cloud', 'login', '--help'],
  ['--mode', 'self-hosted', '--help'],
  ['--mode', 'self-hosted', 'login', '--help'],
]) {
  test(`starts without fs/promises constants: struct ${args.join(' ')}`, () => {
    const result = node([cli, ...args]);
    assert.equal(result.status, 0, result.stderr || result.stdout);
    assert.match(result.stdout, /^Usage: struct/);
  });
}

test('without fs/promises constants, opening a browser reports false instead of throwing', () => {
  const flow = pathToFileURL(fileURLToPath(new URL('../dist/auth/oauth-flow.js', import.meta.url))).href;
  const result = node([
    '--input-type=module',
    '-e',
    `const { openBrowser } = await import(${JSON.stringify(flow)}); console.log(await openBrowser('http://127.0.0.1:9/'));`,
  ]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout.trim(), 'false');
});
