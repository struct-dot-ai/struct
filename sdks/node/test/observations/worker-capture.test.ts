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

import { afterAll, beforeAll, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';

import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { type Freshness, systemClocks } from '../../src/observations/runtime/freshness.js';
import { WorkerLink } from '../../src/observations/runtime/worker-link.js';
import { CALLS, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { RecordReader, type RecordTarget } from '../../src/observations/runtime/worker-records.js';
import { startWorkerRuntime } from '../../src/observations/runtime/worker-runtime.js';
import { BLOCK_BYTES, connectThreads, CONTROL_BYTES, PARENT, peekThreads } from '../../src/observations/worker-threads.js';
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
  ]);
  api = await fakeApi();

  app = mkdtempSync(path.join(tmpdir(), 'struct-worker-thread-'));
  write('package.json', JSON.stringify({ name: '@acme/app', type: 'module' }));
  write('src/work.mjs', 'export function work(n) { return n + 1; }\n');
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

/** Runs the app in a child process; asynchronously, so this process's fake API can answer it. */
async function run(args: string[]): Promise<{ report: any; stdout: string; stderr: string }> {
  const options = { ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT };
  const child = spawn(process.execPath, args, {
    cwd: app,
    timeout: 30_000,
    env: { PATH: process.env.PATH, INIT_OPTIONS: JSON.stringify(options) },
  });
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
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
});

it('tells the main thread of the function that is called first, though its file has more than there is room for', () => {
  connectThreads();
  const threads = peekThreads()!, link = new WorkerLink({ ...threads, parent: 7 }, 2), main = new WorkerMemory(threads), told: number[] = [], ignore = () => undefined;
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
  // None of them has an Observation: their guards sleep, and the capture code isn't loaded.
  expect([large.slots[0], large.slots[9_999], large.slots[10]]).toEqual([0, 0, 1]);
  expect(link.runtime).toBeUndefined();
  // The same file again shares the record, a changed one gets none.
  expect(link.module('@acme/app/src/large.mjs', '', [...sites], [])).toBe(large);
  expect(link.module('@acme/app/src/large.mjs', '', sites.slice(1), [])).toBeUndefined();
  // Who started this thread, for when that one ends.
  expect(new Int32Array(threads.shared, CONTROL_BYTES + (main.size - 1) * BLOCK_BYTES)[PARENT]).toBe(7);
  block.free();
});

/** The capture code of a worker thread, run in this one, with what the main thread does to it and reads from it. */
function workerHere(thread: number) {
  connectThreads();
  const threads = peekThreads()!, main = new WorkerMemory(threads), link = new WorkerLink(threads, thread);
  const load = (file: string) => link.module('@acme/app/src/' + file, '', [{ symbol: 'work', line: 1, params: ['n'], async: false, kind: 'function' }], [])!;
  load('first.mjs');
  const block = range(0, main.size).map((i) => main.block(i)).find(({ owner }) => owner === thread)!, reader = new RecordReader(block);
  link.runtime = startWorkerRuntime(link, block);
  // The file whose function has the Observations comes later.
  const work = load('work.mjs'), queue = new Core(() => null), refused: Record<string, number> = {}, ignore = () => undefined;
  const target: RecordTarget = {
    hasRoom: () => true, lose: ignore, module: ignore, offer: (record, bytes) => queue.offer(record, bytes),
    refuse: (reason, count) => (refused[reason] = (refused[reason] ?? 0) + count),
  };
  expect(queue.configure({ resource: [] })).toBeNull();
  main.resetFaults();
  onTestFinished(() => (main.stop(), block.free()));
  return {
    main, link, block, refused, enter: () => work.enter(0, undefined, [1]), exit: (token: number) => token === 0 || work.exit(token, 0, 2),
    publish: (id: string, revision = 1, redaction?: string[]) => {
      const used = records.filter(({ observation }) => observation === id);
      const { payload, ...size } = configPackage(used, [{ id, definitions: [used[0].record.artifact.definition_id] }]);
      const scope = { tenantId: 't', service: SERVICE, environment: ENVIRONMENT, incarnation: 'r' };
      const descriptor = Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope, result: { revision }, ...size }));
      main.publish({ descriptor, payload, extras: Buffer.from(JSON.stringify({ started: null, redaction })) }, []);
    },
    poll: (ago = 0) => main.polled({ wallAt: Date.now() - ago, monotonicAt: systemClocks.monotonic() - ago } as Freshness),
    /** The events since the last time, with what each has of `work.n`. */
    recorded: () => {
      reader.read(target);
      const batch = queue.drain();
      return batch === null ? [] : decodeAll(batch, records).events.map(({ event, fields }) => [event, ...Object.values(fields['work.n'] ?? {})].join(' '));
    },
  };
}

it('stops capturing when it can\'t take new Observations, and tries again after the next poll', () => {
  const { main, publish, poll, enter, exit, recorded } = workerHere(1);
  publish('obs_return');
  poll();
  exit(enter());
  expect(recorded()).toEqual(['work.return']);
  const open = enter();
  publish('obs_work');
  const copy = vi.spyOn(WorkerMemory.prototype, 'published').mockReturnValue(undefined);
  for (const token of [enter(), open, enter()]) exit(token);
  expect(recorded()).toEqual([]);
  // It didn't try again with each call.
  expect(copy).toHaveBeenCalledTimes(10);
  copy.mockRestore();
  poll();
  exit(enter());
  expect(recorded()).toEqual(['work.enter 1']);
  expect(main.faults()).toBe(1);
});

it('takes each change with the next start or end of a call, also one from an earlier revision', () => {
  const { main, publish, poll, enter, exit, recorded } = workerHere(1);
  publish('obs_return', 2);
  poll();
  const open = enter();
  main.stop();
  exit(open);
  exit(enter());
  expect(recorded()).toEqual([]);
  // The main thread's runtime started anew.
  publish('obs_work');
  exit(enter());
  publish('obs_work', 1, ['work.n']);
  exit(enter());
  expect(recorded()).toEqual(['work.enter 1', 'work.enter redacted']);
});

it('captures nothing by configuration the main thread hasn\'t confirmed for 10 s, until it does', () => {
  const { link, publish, poll, enter, exit, recorded } = workerHere(1), tick = vi.spyOn(Core.prototype, 'tick');
  const captured = () => (exit(enter()), recorded());
  publish('obs_work');
  poll();
  expect(captured()).toEqual(['work.enter 1']);
  // As if that poll was 11 s ago. Then one that this thread hears of 11 s late.
  (Reflect.get(link.runtime!, 'freshness') as Freshness).monotonicAt -= 11_000;
  expect(captured()).toEqual([]);
  poll(11_000);
  expect(captured()).toEqual([]);
  poll();
  expect(captured()).toEqual(['work.enter 1']);
  // What the main thread does each second, such as ending a span that is open for too long.
  expect(tick).toHaveBeenCalledTimes(3);
  tick.mockRestore();
});

it('stops for good after ten errors in all workers together', () => {
  const { main, link, publish, poll, enter } = workerHere(1);
  publish('obs_return');
  poll();
  main.faults(9);
  expect(enter()).not.toBe(0);
  publish('obs_work');
  vi.spyOn(Core.prototype, 'init').mockImplementationOnce(() => { throw new RangeError('Maximum call stack size exceeded'); });
  for (let i = 0; i < 2; i++, poll()) expect([enter(), link.runtime]).toEqual([0, undefined]);
});

it('has at most half as many calls open in all workers as the main thread may have, counts the others, and gives back what ends', () => {
  const { main, block, refused, publish, poll, enter, exit, recorded } = workerHere(1), other = main.claim(2)!;
  publish('obs_return');
  poll();
  other.setHeld(CALLS, 1_500);
  const tokens = range(0, 1_000).map(enter).filter((token) => token !== 0);
  recorded();
  expect([tokens.length, refused]).toEqual([548, { open_call_limit: 452 }]);
  tokens.forEach(exit);
  expect(block.held(CALLS)).toBe(0);
  other.free();
});
