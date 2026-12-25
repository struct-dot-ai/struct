/**
 * An app deployed as a traced copy still starts Observations. Next.js's standalone output holds
 * only the files its tracer can follow from the app's code. A file the SDK loads in a way the
 * tracer can't follow is missing there, and Observations never start. This copies the files of
 * each build that are reached through literal `import` and `require` calls into an empty folder
 * and runs the copy. esbuild finds them: like the tracer that webpack builds use in Next.js 15.0
 * to 16.2, it follows those calls and not `createRequire()`.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdtempSync, readdirSync, realpathSync, rmSync, statSync, symlinkSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { build } from 'esbuild';
import { afterAll, beforeAll, expect, it } from 'vitest';

import { observationsNodeSupported } from '../../src/observations/runtime/index.js';

const packageDir = fileURLToPath(new URL('../..', import.meta.url));
const supported = observationsNodeSupported(process.versions.node);
const copy = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-traced-')));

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

afterAll(() => rmSync(copy, { recursive: true, force: true }));

const START = `
struct.init({ ingestKey: 'sk-runtime', endpoint: 'http://127.0.0.1:9', apiUrl: 'http://127.0.0.1:9', serviceName: 'svc', environment: 'production' });
const started = Boolean(globalThis[Symbol.for('struct.observations.runtime/1')]?.owner);
Promise.resolve(struct.shutdown(1000)).finally(() => console.log(JSON.stringify({ started })));
`;

it.runIf(supported).each(['esm', 'commonjs'] as const)('a traced copy of the %s build starts Observations', async (dialect) => {
  const entry = path.join('dist', dialect, 'index.js');
  const { metafile } = await build({
    absWorkingDir: packageDir,
    entryPoints: [entry],
    bundle: true,
    platform: 'node',
    format: dialect === 'esm' ? 'esm' : 'cjs',
    packages: 'external',
    outdir: 'unused',
    write: false,
    metafile: true,
    logLevel: 'silent',
  });
  // Loaded in worker threads only.
  for (const file of ['worker-link.js', 'worker-runtime.js']) {
    expect(Object.keys(metafile.inputs)).toContain(`dist/${dialect}/observations/runtime/${file}`);
  }
  const target = path.join(copy, dialect);
  for (const file of [...Object.keys(metafile.inputs), path.join('dist', dialect, 'package.json')]) {
    cpSync(path.join(packageDir, file), path.join(target, file));
  }
  symlinkSync(path.join(packageDir, 'node_modules'), path.join(target, 'node_modules'), 'junction');

  const sdk = path.join(target, entry);
  const args =
    dialect === 'esm'
      ? ['--input-type=module', '-e', `const { struct } = await import(${JSON.stringify(pathToFileURL(sdk).href)});${START}`]
      : ['-e', `const { struct } = require(${JSON.stringify(sdk)});${START}`];
  const child = spawnSync(process.execPath, args, { cwd: target, encoding: 'utf8', timeout: 20_000, env: { PATH: process.env.PATH } });
  expect(child.status, child.stderr).toBe(0);
  expect(JSON.parse(child.stdout.trim().split('\n').at(-1)!)).toEqual({ started: true });
});
