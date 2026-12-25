/**
 * Observations in worker threads. A worker that runs the app's own code captures, whatever else it
 * does, and the main thread sends it: one runtime polls, delivers and reports health for the process.
 * This runs the built package in child processes against the local fake API.
 */
import { execFileSync, spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import type { EventRecord } from '../../src/observations/runtime/core/codec.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { Freshness } from '../../src/observations/runtime/freshness.js';
import { WorkerLink } from '../../src/observations/runtime/worker-link.js';
import { WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { RecordReader } from '../../src/observations/runtime/worker-records.js';
import { startWorkerRuntime } from '../../src/observations/runtime/worker-runtime.js';
import { connectThreads, peekThreads } from '../../src/observations/worker-threads.js';
import {
  cleanupHarness,
  compile,
  configPackage,
  decodeAll,
  ENVIRONMENT,
  fakeApi,
  SERVICE,
  type DefinitionRecord,
  type FakeApi,
} from './runtime-harness.js';

const packageDir = fileURLToPath(new URL('../..', import.meta.url));
const built = (file: string) => path.join(packageDir, 'dist', file);
const sdk = JSON.stringify(pathToFileURL(built('esm/index.js')).href);
/** Until the preload does so, `connect.mjs` connects the threads. */
const FLAGS = ['./connect.mjs', pathToFileURL(built('esm/observations/preload.js')).href, './init.mjs'].flatMap((file) => ['--import', file]);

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

/** Serves these Observations from now on. */
function serve(...observations: string[]): void {
  const used = records.filter(({ observation }) => observations.includes(observation));
  api.serve(used, used.map(({ observation, record }) => ({ id: observation, definitions: [record.artifact.definition_id] })));
}

beforeAll(async () => {
  const outputs = ['esm/index.js', 'esm/observations/preload.js'].map(built);
  const sources = Math.max(newestMtime(path.join(packageDir, 'src')), statSync(path.join(packageDir, 'package.json')).mtimeMs);
  if (!outputs.every((file) => existsSync(file) && statSync(file).mtimeMs >= sources)) {
    execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' });
  }
  const target = { module: '@acme/app/src/work.mjs', symbol: 'work' };
  const capture = { n: { read: "args['n']", type: 'int' } };
  const attributes = { 'work.n': { field: 'n' } };
  const enter = { event: { name: 'work.enter', severity: 'info', attributes } };
  records = compile([
    { observation: 'obs_work', definition: { target, at: { event: 'enter' }, capture, emit: enter } },
    { observation: 'obs_return', definition: { target, at: { event: 'return' }, emit: { event: { name: 'work.return', severity: 'info', attributes: {} } } } },
    {
      observation: 'obs_held',
      definition: {
        target: { module: '@acme/app/src/work.mjs', symbol: 'held' },
        start: { at: { event: 'enter' }, capture },
        end: { events: ['return', 'unwind'] },
        emit: { span: { name: 'held', kind: 'internal', parent: 'root', attributes } },
      },
    },
  ]);
  api = await fakeApi();

  app = mkdtempSync(path.join(tmpdir(), 'struct-worker-thread-'));
  write('package.json', JSON.stringify({ name: '@acme/app', type: 'module' }));
  write('src/work.mjs', 'export function work(n) { return n + 1; }\nexport async function held(n, gate) { await gate; return n; }\n');
  write('connect.mjs', `import { connectThreads } from ${JSON.stringify(pathToFileURL(built('esm/observations/worker-threads.js')).href)};\nconnectThreads();\n`);
  // The app's startup module, run by `--import` in the main thread and again in each worker.
  write('init.mjs', `import { struct } from ${sdk};\nstruct.init(JSON.parse(process.env.INIT_OPTIONS));\n`);
  // Imported first by the main threads below. The runtime's own timers and requests don't keep Node
  // alive, so `alive` does until the end.
  write(
    'src/app.mjs',
    `import { once } from 'node:events';
import { Worker } from 'node:worker_threads';
import { struct } from ${sdk};
const alive = setInterval(() => {}, 1000);
export const runtime = globalThis[Symbol.for('struct.observations.runtime/1')]?.owner;
await runtime?.ready;
await runtime?.pollNow();
export const start = (file, options) => new Worker(new URL(file, import.meta.url), options);
export const message = async (worker) => (await once(worker, 'message'))[0];
export async function finish(report = {}) {
  await struct.shutdown(5000);
  clearInterval(alive);
  console.log(JSON.stringify(report));
}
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
  serve('obs_work');
});

/** Runs the app in a child process; asynchronously, so this process's fake API can answer it. `stop` tells it to end. */
async function run(args: string[], extraEnv: Record<string, string> = {}, init: object = {}, stop?: Promise<void>): Promise<{ report: any; stdout: string; stderr: string }> {
  const options = { ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT, ...init };
  const child = spawn(process.execPath, args, {
    cwd: app,
    timeout: 30_000,
    env: { PATH: process.env.PATH, INIT_OPTIONS: JSON.stringify(options), ...extraEnv },
  });
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  void stop?.then(() => child.stdin.end('stop'));
  const status = await new Promise<number | null>((resolve) => child.on('close', resolve));
  expect(status, stderr).toBe(0);
  return { report: JSON.parse(stdout.trim().split('\n').at(-1)!), stdout, stderr };
}

/** Health conditions are OTLP log records named `struct.observations.health`, sent uncompressed. */
function healthSent(): boolean {
  return api.requests.some((request) => request.body.includes('struct.observations.health'));
}

const received = () => api.batches.map((batch) => decodeAll(batch, records));
/** The numbers the received events carry, in order. */
function captured(name = 'work.enter'): number[] {
  const events = received().flatMap((batch) => batch.events).filter(({ event }) => event === name);
  return events.map(({ fields }) => Number(fields['work.n']?.int)).sort((a, b) => a - b);
}
const range = (from: number, to: number) => Array.from({ length: to - from }, (_, i) => from + i);

async function until(condition: () => boolean, what: string): Promise<void> {
  for (const from = Date.now(); !condition(); ) {
    if (Date.now() - from > 15_000) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

describe.runIf(supportsLoadTimeTransform(process.versions.node))('a worker thread that runs the app\'s code', () => {
  it('captures from its first call on, as do the workers it starts, with the main thread\'s runtime only', async () => {
    write(
      'src/first.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { work } from './work.mjs';
import { start, message } from './app.mjs';
for (let n = 0; n < 3; n++) work(workerData + n);
if (workerData < 30) await message(start('./first.mjs', { workerData: workerData + 10 }));
parentPort.postMessage(globalThis[Symbol.for('struct.observations.runtime/1')].owner === undefined);
process.exit();
`
    );
    write(
      'src/main.mjs',
      `import { runtime, start, message, finish } from './app.mjs';
import { work } from './work.mjs';
const without = await message(start('./first.mjs', { workerData: 10 }));
work(7);
await finish({ main: runtime !== undefined, worker: without });
`
    );
    const { report, stderr } = await run([...FLAGS, 'src/main.mjs']);
    expect(report).toEqual({ main: true, worker: true });
    expect(captured()).toEqual([7, 10, 11, 12, 20, 21, 22, 30, 31, 32]);
    expect(healthSent()).toBe(false);
    expect(stderr).toBe('');
  });

  it('takes a change of Observations in the middle of one synchronous job, and loses nothing when terminated', { timeout: 60_000 }, async () => {
    write(
      'src/job.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { work } from './work.mjs';
parentPort.postMessage('started');
for (;;) {
  work(Atomics.load(workerData, 0));
  Atomics.add(workerData, 0, 1);
  Atomics.wait(workerData, 1, 0, 2);
}
`
    );
    write(
      'src/long.mjs',
      `import { start, message, finish } from './app.mjs';
const calls = new Int32Array(new SharedArrayBuffer(8));
const worker = start('./job.mjs', { workerData: calls });
await message(worker);
await new Promise((resolve) => process.stdin.once('data', resolve));
process.stdin.destroy();
await worker.terminate();
await finish({ calls: Atomics.load(calls, 0) });
`
    );
    let stop!: () => void;
    const job = run([...FLAGS, 'src/long.mjs'], {}, { observationPollIntervalMs: 500 }, new Promise((resolve) => (stop = resolve)));
    await until(() => captured().length > 0, 'the first events');
    serve('obs_work', 'obs_return');
    await until(() => captured('work.return').length > 0, 'the Observation added meanwhile');
    serve('obs_work');
    // What was under way when the change arrived, and then no more of it.
    await until(() => received().at(-1)?.events.every(({ event }) => event === 'work.enter') === true, 'the Observation removed meanwhile');
    stop();
    const { report } = await job;
    // The last call may have been cut off before it was counted.
    expect(captured().slice(0, report.calls)).toEqual(range(0, report.calls));
    expect(captured().length - report.calls).toBeLessThanOrEqual(1);
    expect(captured('work.return').length).toBeLessThan(report.calls);
  });

  it('lets all workers together have half as many open calls as the main thread, and gives an ended worker\'s part to the next', async () => {
    serve('obs_held');
    write(
      'src/held-worker.mjs',
      `import { once } from 'node:events';
import { parentPort, workerData } from 'node:worker_threads';
import { held } from './work.mjs';
const finish = once(parentPort, 'message');
const calls = Array.from({ length: 400 }, (_, n) => held(workerData + n, finish));
parentPort.postMessage('open');
await Promise.all(calls);
parentPort.postMessage('done');
`
    );
    // Its worker ends with it.
    write(
      'src/outer-worker.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { start } from './app.mjs';
start('./held-worker.mjs', { workerData }).on('message', (message) => parentPort.postMessage(message));
`
    );
    write(
      'src/held.mjs',
      `import { start, message, finish } from './app.mjs';
import { held } from './work.mjs';
const hold = (from, count) => Promise.all(Array.from({ length: count }, (_, n) => held(from + n, new Promise(setImmediate))));
const first = start('./outer-worker.mjs', { workerData: 0 });
await message(first);
const second = start('./held-worker.mjs', { workerData: 1000 });
await message(second);
await hold(2000, 1200);
second.postMessage('finish');
await message(second);
await first.terminate();
const third = start('./held-worker.mjs', { workerData: 4000 });
await message(third);
third.postMessage('finish');
await message(third);
await finish();
`
    );
    await run([...FLAGS, 'src/held.mjs']);
    const spans = received().flatMap((batch) => batch.spans).map(({ contributions }) => Number(contributions[0].fields['work.n']?.int)).sort((a, b) => a - b);
    // 1,000 on the main thread, whatever the workers have open. 500 in the workers: 400 of the first, which never finished, and 100 of the second.
    expect(spans).toEqual([...range(1000, 1100), ...range(2000, 3000), ...range(4000, 4400)]);
  });
});

it('tells the main thread of the function that is called first, though its file has more than there is room for', () => {
  connectThreads();
  const threads = peekThreads()!, link = new WorkerLink(threads, 2), main = new WorkerMemory(threads), told: number[] = [], ignore = () => undefined;
  const sites = range(0, 10_000).map((line) => ({ symbol: 'work' + line, line, params: ['n', 'kind'], async: false, kind: 'function' }));
  const large = link.module('@acme/app/src/large.mjs', '', sites, [])!, block = main.block(main.size - 1), reader = new RecordReader(block);
  const read = () => reader.read({ hasRoom: () => true, offer: ignore, lose: ignore, refuse: ignore, module: (_, part) => told.push(part) });
  large.enter(9_999, undefined, []);
  read();
  expect(told.length).toBeLessThan(20);
  expect(told.at(-1)).toBe(39);
  for (let i = 0; i < 10; i++) {
    large.enter(i, undefined, []);
    read();
  }
  expect(told.sort((a, b) => a - b)).toEqual(range(0, block.modules));
});

it('stops capturing when it can\'t take new Observations, and tries again after the next poll', () => {
  connectThreads();
  // A worker's runtime, run in this thread.
  const threads = peekThreads()!, link = new WorkerLink(threads, 1), main = new WorkerMemory(threads), freshness = new Freshness();
  const work = link.module('@acme/app/src/work.mjs', '', [{ symbol: 'work', line: 1, params: ['n'], async: false, kind: 'function' }], [])!;
  link.runtime = startWorkerRuntime(link, main.block(0));
  const publish = (id: string) => {
    const used = records.filter(({ observation }) => observation === id);
    const { payload, ...size } = configPackage(used, [{ id, definitions: [used[0].record.artifact.definition_id] }]);
    const descriptor = Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'r' }, ...size }));
    main.publish({ descriptor, payload, extras: Buffer.from('{}') }, []);
  };
  const poll = () => (freshness.renew(), main.polled(freshness));
  const enter = () => work.enter(0, undefined, [1]), exit = (token: number) => token === 0 || work.exit(token, 0, 2);
  const ids: string[] = [], ignore = () => undefined, reader = new RecordReader(main.block(0));
  const recorded = () => {
    reader.read({ hasRoom: () => true, offer: (record) => ids.push((record as EventRecord).entry.observationId), lose: ignore, refuse: ignore, module: ignore });
    return ids.splice(0);
  };
  publish('obs_return');
  poll();
  exit(enter());
  expect(recorded()).toEqual(['obs_return']);
  const open = enter();
  publish('obs_work');
  vi.spyOn(Core.prototype, 'init').mockImplementationOnce(() => { throw new RangeError('Maximum call stack size exceeded'); });
  exit(enter());
  exit(open);
  exit(enter());
  expect(recorded()).toEqual([]);
  poll();
  exit(enter());
  expect(recorded()).toEqual(['obs_work']);
  expect(main.faults()).toBe(1);
});
