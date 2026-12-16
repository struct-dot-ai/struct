/**
 * an `init()` that starts no Observations loads none of the runtime, its JavaScript
 * core or its transport; one that starts them loads them before it returns. Neither loads Node's
 * bundled undici, which an ESM import of `node:http` would load through its lazy getters. This runs the built
 * package in child processes, through both the ESM and the CommonJS entry, so the real module
 * graph is what's checked (the unit suite replaces the runtime loader with a static import).
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, readdirSync, statSync } from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath } from 'node:url';

import { beforeAll, describe, expect, it } from 'vitest';

const packageDir = fileURLToPath(new URL('../..', import.meta.url));

function newestMtime(dir: string): number {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    newest = Math.max(newest, entry.isDirectory() ? newestMtime(full) : statSync(full).mtimeMs);
  }
  return newest;
}

beforeAll(() => {
  const outputs = ['dist/esm/index.js', 'dist/commonjs/index.js'].map((file) => path.join(packageDir, file));
  const sources = Math.max(newestMtime(path.join(packageDir, 'src')), statSync(path.join(packageDir, 'package.json')).mtimeMs);
  if (outputs.every((file) => existsSync(file) && statSync(file).mtimeMs >= sources)) return;
  execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' });
}, 180_000);

// The runtime modules a start loads; none may load without one.
const RUNTIME = ['start.js', 'runtime.js', 'core.js', 'values.js', 'codec.js', 'http.js', 'delivery.js', 'config-client.js'];

const OPTIONS = {
  ingestKey: { ingestKey: 'pk-ingest', serviceName: 'svc', environment: 'production' },
  noApiUrl: { ingestKey: 'sk-runtime', endpoint: 'http://127.0.0.1:9', serviceName: 'svc', environment: 'production' },
  off: { ingestKey: 'sk-runtime', apiUrl: 'http://127.0.0.1:9', observations: false, serviceName: 'svc', environment: 'production' },
  started: { ingestKey: 'sk-runtime', endpoint: 'http://127.0.0.1:9', apiUrl: 'http://127.0.0.1:9', serviceName: 'svc', environment: 'production' },
};

// Prints the runtime files loaded before init(), those loaded by the time it returned, and
// whether a runtime owned the guards then.
const REPORT = `
const owner = () => Boolean(globalThis[Symbol.for('struct.observations.runtime/1')]?.owner);
const before = loaded();
struct.init(JSON.parse(process.argv.at(-1)));
const after = loaded();
const started = owner();
const undici = process.moduleLoadList.some((name) => name.includes('undici'));
Promise.resolve(struct.shutdown(1000)).finally(() => console.log(JSON.stringify({ before, after, started, undici })));
`;

const ESM = `
import { registerHooks } from 'node:module';
const seen = new Set();
registerHooks({ resolve(specifier, context, next) { const r = next(specifier, context); seen.add(r.url); return r; } });
const files = () => [...seen].filter((u) => u.includes('/observations/runtime/')).map((u) => u.split('/').pop()).sort();
const loaded = files;
const { struct } = await import(${JSON.stringify(new URL('dist/esm/index.js', 'file://' + packageDir + '/').href)});
${REPORT}`;

const CJS = `
const { struct } = require(${JSON.stringify(path.join(packageDir, 'dist/commonjs/index.js'))});
const loaded = () => Object.keys(require.cache).filter((f) => f.includes('/observations/runtime/')).map((f) => f.split('/').pop()).sort();
${REPORT}`;

function run(entry: 'esm' | 'cjs', options: object): { before: string[]; after: string[]; started: boolean; undici: boolean } {
  const args = entry === 'esm' ? ['--input-type=module', '-e', ESM, JSON.stringify(options)] : ['-e', CJS, JSON.stringify(options)];
  const child = spawnSync(process.execPath, args, { cwd: packageDir, encoding: 'utf8', timeout: 20_000, env: { PATH: process.env.PATH } });
  expect(child.status, child.stderr).toBe(0);
  return JSON.parse(child.stdout.trim().split('\n').at(-1)!);
}

const hooks = typeof (await import('node:module')).registerHooks === 'function';

describe.each(['esm', 'cjs'] as const)('%s entry', (entry) => {
  const skip = entry === 'esm' && !hooks;

  it.skipIf(skip).each(['ingestKey', 'noApiUrl', 'off'] as const)(
    'an init() that starts no Observations (%s) loads none of the runtime',
    (name) => {
      const result = run(entry, OPTIONS[name]);
      expect(result.started).toBe(false);
      expect(result.after.filter((file) => RUNTIME.includes(file))).toEqual([]);
      expect(result.undici).toBe(false);
    }
  );

  it.skipIf(skip)('an init() that starts Observations loads the runtime before it returns', () => {
    const result = run(entry, OPTIONS.started);
    expect(result.before.filter((file) => RUNTIME.includes(file))).toEqual([]);
    expect(result.after).toEqual(expect.arrayContaining(['start.js', 'runtime.js', 'core.js']));
    expect(result.started).toBe(true);
    expect(result.undici).toBe(false);
  });
});
