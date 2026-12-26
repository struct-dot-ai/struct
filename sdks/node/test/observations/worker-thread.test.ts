/**
 * Observations off the main thread: a worker thread whose startup runs `struct.init()`, either
 * directly or because Node passes the app's `--import` preloads to every worker (as in pino's
 * transport thread), starts nothing and sends no health condition, while the main thread captures
 * and stays healthy. This runs the built package in child processes against the local fake API.
 */
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest';

import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import { observationsNodeSupported } from '../../src/observations/runtime/index.js';
import {
  cleanupHarness,
  compile,
  decode,
  ENVIRONMENT,
  fakeApi,
  SERVICE,
  type DefinitionRecord,
  type FakeApi,
} from './runtime-harness.js';

const packageDir = fileURLToPath(new URL('../..', import.meta.url));
const sdk = pathToFileURL(path.join(packageDir, 'dist/esm/index.js')).href;
const preload = pathToFileURL(path.join(packageDir, 'dist/esm/observations/preload.js')).href;
const WORKER_LINE = 'Observations run on the main thread only; this worker thread captures nothing';

function newestMtime(dir: string): number {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    newest = Math.max(newest, entry.isDirectory() ? newestMtime(full) : statSync(full).mtimeMs);
  }
  return newest;
}

let api: FakeApi;
let records: DefinitionRecord[];
let app: string;

function write(file: string, text: string): void {
  mkdirSync(path.dirname(path.join(app, file)), { recursive: true });
  writeFileSync(path.join(app, file), text);
}

beforeAll(async () => {
  const outputs = ['dist/esm/index.js', 'dist/esm/observations/preload.js'].map((file) => path.join(packageDir, file));
  const sources = Math.max(newestMtime(path.join(packageDir, 'src')), statSync(path.join(packageDir, 'package.json')).mtimeMs);
  if (!outputs.every((file) => existsSync(file) && statSync(file).mtimeMs >= sources)) {
    execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' });
  }
  records = compile([
    {
      observation: 'obs_work',
      definition: {
        target: { module: '@acme/app/src/work.mjs', symbol: 'work' },
        at: { event: 'enter' },
        capture: { n: { read: "args['n']", type: 'int' } },
        emit: { event: { name: 'work.enter', severity: 'info', attributes: { 'work.n': { field: 'n' } } } },
      },
    },
  ]);
  api = await fakeApi();
  api.serve(records, [{ id: 'obs_work', definitions: [records[0].record.artifact.definition_id] }]);

  app = mkdtempSync(path.join(tmpdir(), 'struct-worker-thread-'));
  write('package.json', JSON.stringify({ name: '@acme/app', type: 'module' }));
  write('src/work.mjs', 'export function work(n) { return n + 1; }\n');
  // The app's startup module, run by `--import` in the main thread and again in each worker.
  write(
    'init.mjs',
    `import { struct } from ${JSON.stringify(sdk)};
struct.init(JSON.parse(process.env.INIT_OPTIONS));
`
  );
  // A worker that loads the guarded module and calls it, sends what its SDK holds, as a
  // long-lived worker would, then says whether a runtime started.
  write(
    'src/worker.mjs',
    `import { parentPort } from 'node:worker_threads';
import { struct } from ${JSON.stringify(sdk)};
import { work } from './work.mjs';
work(100);
const owner = globalThis[Symbol.for('struct.observations.runtime/1')]?.owner;
await struct.shutdown(2000);
parentPort.postMessage({ started: owner !== undefined });
`
  );
  // Starts the worker and waits for its report and exit.
  write(
    'src/run-worker.mjs',
    `import { Worker } from 'node:worker_threads';
export function runWorker(url) {
  return new Promise((resolve, reject) => {
    const worker = new Worker(url);
    let report;
    worker.on('message', (message) => { report = message; });
    worker.on('error', reject);
    worker.on('exit', () => resolve(report));
  });
}
`
  );
  // No SDK in the main thread: the worker itself imports the SDK and calls init().
  write(
    'src/direct.mjs',
    `import { runWorker } from './run-worker.mjs';
const url = new URL('data:text/javascript,' + encodeURIComponent(\`
import { parentPort } from 'node:worker_threads';
import { struct } from ${JSON.stringify(sdk)};
struct.init(JSON.parse(process.env.INIT_OPTIONS));
const owner = globalThis[Symbol.for('struct.observations.runtime/1')]?.owner;
await struct.shutdown(2000);
parentPort.postMessage({ started: owner !== undefined });
\`));
const worker = await runWorker(url);
console.log(JSON.stringify({ worker }));
`
  );
  // The SDK came in by flags: the main thread binds and captures, then a worker re-runs them.
  write(
    'src/main.mjs',
    `import { struct } from ${JSON.stringify(sdk)};
import { work } from './work.mjs';
import { runWorker } from './run-worker.mjs';
// The runtime's own timers and requests don't keep Node alive; this does until the end.
const alive = setInterval(() => {}, 1000);
const runtime = globalThis[Symbol.for('struct.observations.runtime/1')]?.owner;
await runtime?.ready;
await runtime?.pollNow();
const worker = await runWorker(new URL('./worker.mjs', import.meta.url));
work(7);
await struct.shutdown(5000);
clearInterval(alive);
console.log(JSON.stringify({ main: { started: runtime !== undefined }, worker }));
`
  );
  // What a function looks like in each thread once its file is loaded.
  write(
    'src/source-worker.mjs',
    `import { parentPort } from 'node:worker_threads';
import { work } from './work.mjs';
parentPort.postMessage(String(work));
`
  );
  write(
    'src/sources.mjs',
    `import { work } from './work.mjs';
import { runWorker } from './run-worker.mjs';
const worker = await runWorker(new URL('./source-worker.mjs', import.meta.url));
console.log(JSON.stringify({ main: String(work), worker }));
`
  );
}, 300_000);

afterAll(async () => {
  await api?.close();
  if (app) rmSync(app, { recursive: true, force: true });
  cleanupHarness();
});

beforeEach(() => {
  api.requests.length = 0;
  api.batches.length = 0;
});

/** Runs the app in a child process; asynchronously, so this process's fake API can answer it. */
async function run(args: string[], extraEnv: Record<string, string> = {}): Promise<{ report: any; stdout: string; stderr: string }> {
  const options = { ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT };
  const child = spawn(process.execPath, args, {
    cwd: app,
    timeout: 30_000,
    env: { PATH: process.env.PATH, INIT_OPTIONS: JSON.stringify(options), ...extraEnv },
  });
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const status = await new Promise<number | null>((resolve) => child.on('close', resolve));
  expect(status, stderr).toBe(0);
  return { report: JSON.parse(stdout.trim().split('\n').at(-1)!), stdout, stderr };
}

/** Health conditions are OTLP log records named \`struct.observations.health\`, sent uncompressed. */
function healthSent(): boolean {
  return api.requests.some((request) => request.body.includes('struct.observations.health'));
}

const configPolls = () => api.requests.filter((request) => request.path === '/api/observations/runtime/config').length;

const preloadSupported = supportsLoadTimeTransform(process.versions.node);

describe.runIf(observationsNodeSupported(process.versions.node))('struct.init() off the main thread', () => {
  it('in a Worker starts nothing, polls nothing and sends no health condition', async () => {
    const { report, stdout, stderr } = await run(['src/direct.mjs']);
    expect(report.worker).toEqual({ started: false });
    expect(configPolls()).toBe(0);
    expect(api.batches).toEqual([]);
    expect(healthSent()).toBe(false);
    expect(stderr).not.toContain('[struct-sdk]');
    expect(stdout).not.toContain(WORKER_LINE);
  });

  it('writes at most one debug line about it, only with STRUCT_SDK_LOG=1', async () => {
    const { stdout, stderr } = await run(['src/direct.mjs'], { STRUCT_SDK_LOG: '1' });
    expect(stdout.split('\n').filter((line) => line.includes(WORKER_LINE))).toHaveLength(1);
    expect(stderr).not.toContain('[struct-sdk]');
  });

  it.runIf(preloadSupported)('re-run by inherited --import flags leaves the main thread capturing and healthy', async () => {
    const { report, stderr } = await run(['--import', preload, '--import', './init.mjs', 'src/main.mjs']);
    expect(report.main).toEqual({ started: true });
    expect(report.worker).toEqual({ started: false });
    expect(stderr).not.toContain('[struct-sdk]');
    expect(configPolls()).toBeGreaterThan(0);
    const events = api.batches.flatMap((batch) => decode(batch, records));
    expect(events.map((event) => [event.observation, event.event, event.fields])).toEqual([
      ['obs_work', 'work.enter', { 'work.n': { int: '7' } }],
    ]);
    expect(healthSent()).toBe(false);
  });

  it.runIf(preloadSupported)("leaves a worker's modules as they are", async () => {
    const { report } = await run(['--import', preload, 'src/sources.mjs']);
    expect(report.main).toContain('__struct_obs_');
    expect(report.worker).toBe('function work(n) { return n + 1; }');
  });
});
