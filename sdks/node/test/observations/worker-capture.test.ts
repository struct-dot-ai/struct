/**
 * Observations in worker threads. A worker that runs the app's own code captures, whatever else it
 * does, and the main thread sends it: one runtime polls, delivers and reports health for the process.
 * This runs the built package in child processes against the local fake API.
 */
import { execFileSync, spawn } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import * as esbuild from 'esbuild';
import { rollup } from 'rollup';
import { afterAll, beforeAll, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';

import { structObservations as esbuildPlugin } from '../../src/observations/esbuild.js';
import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { type Freshness, systemClocks } from '../../src/observations/runtime/freshness.js';
import { observationsNodeSupported } from '../../src/observations/runtime/index.js';
import { WorkerLink } from '../../src/observations/runtime/worker-link.js';
import { CALLS, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { RecordReader, type RecordTarget } from '../../src/observations/runtime/worker-records.js';
import { startWorkerRuntime } from '../../src/observations/runtime/worker-runtime.js';
import { structObservations as rollupPlugin } from '../../src/observations/vite.js';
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
/** The load hook alone, for a main thread that starts Struct in code: its workers don't run `struct.init()`. */
const HOOK = ['--import', pathToFileURL(built('esm/observations/preload.js')).href];
const FLAGS = [...HOOK, '--import', './init.mjs'];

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
  const outputs = ['esm/index.js', 'esm/observations/preload.js', 'commonjs/observations/preload.js'].map(built);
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
    { observation: 'obs_commonjs', definition: { target: { module: '@acme/app/src/work.cjs', symbol: 'work' }, at: { event: 'enter' }, capture, emit: enter } },
    { observation: 'obs_return', definition: { target, at: { event: 'return' }, emit: { event: { name: 'work.return', severity: 'info', attributes: {} } } } },
    {
      observation: 'obs_measure',
      definition: {
        target, at: { event: 'enter' }, capture: { ...capture, kind: { read: "args['kind']", type: 'string' } },
        emit: {
          metrics: [
            { type: 'counter', name: 'work.calls', unit: '{call}', value: 1, attributes: { 'work.kind': { field: 'kind' } } },
            { type: 'gauge', name: 'work.last', unit: '1', value: { field: 'n' }, attributes: {} },
          ],
        },
      },
    },
    {
      observation: 'obs_timed',
      definition: {
        target, start: { at: { event: 'enter' } }, end: { events: ['return', 'unwind'] },
        on: [{
          at: { event: 'return' }, capture: { took: { read: 'duration_s', type: 'float' } },
          emit: { metrics: [{ type: 'histogram', name: 'work.duration', unit: 's', value: { field: 'took' }, attributes: {} }] },
        }],
      },
    },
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
  write('src/work.mjs', 'export function work(n, kind) { return n + 1; }\nexport async function held(n, gate) { await gate; return n; }\n');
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

const supported = observationsNodeSupported(process.versions.node);

describe.runIf(supported && supportsLoadTimeTransform(process.versions.node))('a worker thread that runs the app\'s code', () => {
  it.each([
    ['the load hook and struct.init()', () => FLAGS],
    ['the combined preload', () => ['--import', pathToFileURL(built('esm/start.js')).href]],
  ])('captures from its first call on, as do the workers it starts, with the main thread\'s runtime only: %s', async (_, flags) => {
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
    // The combined preload reads its options from the environment.
    const env = {
      OTEL_SERVICE_NAME: SERVICE, OTEL_RESOURCE_ATTRIBUTES: `deployment.environment.name=${ENVIRONMENT}`,
      STRUCT_INGEST_KEY: 'sk-runtime-test', STRUCT_INGEST_URL: api.url, STRUCT_API_URL: api.url,
    };
    const { report, stderr } = await run([...flags(), 'src/main.mjs'], env);
    expect(report).toEqual({ main: true, worker: true });
    expect(captured()).toEqual([7, 10, 11, 12, 20, 21, 22, 30, 31, 32]);
    expect(healthSent()).toBe(false);
    expect(stderr).toBe('');
  });

  it('captures though it never gets back to its event loop, as in a pool that freezes idle workers', async () => {
    write(
      'src/pool-worker.mjs',
      `import { receiveMessageOnPort, workerData } from 'node:worker_threads';
import { work } from './work.mjs';
const { port, wake } = workerData;
port.postMessage('ready');
for (let done = 0; ; done++) {
  Atomics.wait(wake, 0, done);
  const { message } = receiveMessageOnPort(port);
  port.postMessage(work(message));
}
`
    );
    write(
      'src/pool.mjs',
      `import { once } from 'node:events';
import { MessageChannel } from 'node:worker_threads';
import { start, finish } from './app.mjs';
const { port1, port2 } = new MessageChannel(), wake = new Int32Array(new SharedArrayBuffer(4));
const worker = start('./pool-worker.mjs', { workerData: { port: port2, wake }, transferList: [port2] });
await once(port1, 'message');
for (let n = 0; n < 20; n++) {
  port1.postMessage(n);
  Atomics.add(wake, 0, 1);
  Atomics.notify(wake, 0);
  await once(port1, 'message');
}
await finish();
await worker.terminate();
`
    );
    await run([...FLAGS, 'src/pool.mjs']);
    expect(captured()).toEqual(range(0, 20));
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

  it('loads nothing in a library\'s worker, its capture code only once a function has an Observation, and never the network', async () => {
    const files = "Object.keys(createRequire(import.meta.url).cache).map((file) => file.split(/[\\\\/]/).at(-1)).filter((file) => /^(worker-|config-client|delivery|http|trace-context)/.test(file))";
    const network = "process.moduleLoadList.filter((name) => /^NativeModule (http|https|net|tls)$/.test(name))";
    write('node_modules/logger/package.json', JSON.stringify({ name: 'logger', type: 'module' }));
    const worker = (name: string) => `import { createRequire } from 'node:module';
import { parentPort } from 'node:worker_threads';
import { ${name} } from './${name}.mjs';
${name}(1);
parentPort.postMessage([...${files}, ...${network}].sort());
`;
    write('node_modules/logger/log.mjs', 'export function log() { return 1; }\n');
    write('node_modules/logger/worker.mjs', worker('log'));
    write('src/quiet.mjs', 'export function quiet() { return 1; }\n');
    write('src/quiet-worker.mjs', worker('quiet'));
    write('src/work-worker.mjs', worker('work'));
    write(
      'src/loads.mjs',
      `import '../init.mjs';
import { start, message, finish } from './app.mjs';
const loaded = (file) => message(start(file));
await finish([await loaded('../node_modules/logger/worker.mjs'), await loaded('./quiet-worker.mjs'), await loaded('./work-worker.mjs')]);
`
    );
    const { report } = await run([...HOOK, 'src/loads.mjs']);
    expect(report).toEqual([[], ['worker-link.js'], ['worker-link.js', 'worker-runtime.js']]);
  });

  it('masks what either struct.init() asks for, and captures nothing where one turned Observations off', async () => {
    write(
      'src/options-worker.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { struct } from ${sdk};
import { work } from './work.mjs';
if (workerData.init) struct.init({ ...JSON.parse(process.env.INIT_OPTIONS), ...workerData.init });
work(workerData.n);
if (workerData.second) {
  // The app's second copy of the SDK, for \`require\`.
  process.getBuiltinModule('module').createRequire(import.meta.url)(${JSON.stringify(built('commonjs/index.js'))}).struct.init(JSON.parse(process.env.INIT_OPTIONS));
  work(workerData.n);
}
parentPort.postMessage('done');
`
    );
    write(
      'src/options.mjs',
      `import '../init.mjs';
import { start, message, finish } from './app.mjs';
for (const workerData of JSON.parse(process.env.WORKERS)) {
  await message(start('./options-worker.mjs', { workerData }));
}
await finish();
`
    );
    const masked = { state: 'redacted' };
    const fields = async (init: object, ...workers: { n: number; init?: object; second?: boolean }[]) => {
      api.batches.length = 0;
      await run([...HOOK, 'src/options.mjs'], { WORKERS: JSON.stringify(workers) }, init);
      return received().flatMap((batch) => batch.events).map(({ fields }) => fields['work.n']);
    };
    expect(await fields({}, { n: 1 }, { n: 2, init: { observations: false } }, { n: 3, init: { observationRedactAttributes: ['work.n'] } }, { n: 4, init: { serviceName: 'other-service' } })).toEqual([{ int: '1' }, masked, { int: '4' }]);
    // Whatever service a worker names, what it captures carries the main thread's.
    const naming = (service: string) => api.batches.filter((batch) => Buffer.from(batch).includes(service)).length;
    expect([naming(SERVICE), naming('other-service')]).toEqual([api.batches.length, 0]);
    expect(await fields({ observationRedactAttributes: ['work.*'] }, { n: 5 }, { n: 6, init: { observationRedactAttributes: ['other'] } })).toEqual([masked, masked]);
    // As on the main thread, a second copy of the SDK that wants Observations gets them, also for functions that already ran.
    expect(await fields({}, { n: 7, init: { observations: false }, second: true })).toEqual([{ int: '7' }]);
    // Otherwise the first one decides.
    expect(await fields({}, { n: 8, init: { observationRedactAttributes: ['work.n'] }, second: true })).toEqual([masked, masked]);
  });

  it('links what it captures to the active span of its own OpenTelemetry, or to the context its struct.init() reads', async () => {
    const module = (name: string) => JSON.stringify(pathToFileURL(createRequire(path.join(packageDir, 'package.json')).resolve(name)).href);
    const read = { traceId: 'ab'.repeat(16), spanId: 'cd'.repeat(8), traceFlags: 1 };
    write(
      'src/trace-worker.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { trace } from ${module('@opentelemetry/api')};
import { NodeTracerProvider } from ${module('@opentelemetry/sdk-trace-node')};
import { struct } from ${sdk};
import { work } from './work.mjs';
work(1);
if (workerData) struct.init({ ...JSON.parse(process.env.INIT_OPTIONS), readObservationTraceContext: () => workerData });
new NodeTracerProvider().register();
const active = trace.getTracer('app').startActiveSpan('job', (span) => (work(2), span.end(), span.spanContext()));
work(3);
parentPort.postMessage(active);
`
    );
    write(
      'src/trace.mjs',
      `import '../init.mjs';
import { start, message, finish } from './app.mjs';
const active = await message(start('./trace-worker.mjs'));
await message(start('./trace-worker.mjs', { workerData: ${JSON.stringify(read)} }));
await finish(active);
`
    );
    const { report: active } = await run([...HOOK, 'src/trace.mjs']);
    const traces = received().flatMap((batch) => batch.events).map(({ fields, trace_id, span_id }) => [Number(fields['work.n']?.int), trace_id, span_id]);
    expect(traces).toEqual([
      [1, null, null], [2, active.traceId, active.spanId], [3, null, null],
      [1, null, null], [2, read.traceId, read.spanId], [3, read.traceId, read.spanId],
    ]);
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

  it('counts what it loses while the main thread is too busy to read', async () => {
    write(
      'src/burst-worker.mjs',
      `import { parentPort, workerData } from 'node:worker_threads';
import { work } from './work.mjs';
parentPort.postMessage('started');
Atomics.wait(workerData, 0, 0);
for (let n = 0; n < 20_000; n++) work(n);
Atomics.store(workerData, 1, 1);
Atomics.notify(workerData, 1);
`
    );
    write(
      'src/burst.mjs',
      `import { start, message, finish } from './app.mjs';
const signals = new Int32Array(new SharedArrayBuffer(8));
await message(start('./burst-worker.mjs', { workerData: signals }));
Atomics.store(signals, 0, 1);
Atomics.notify(signals, 0);
Atomics.wait(signals, 1, 0);
await finish();
`
    );
    await run([...FLAGS, 'src/burst.mjs']);
    const kept = captured();
    expect(kept.length).toBeGreaterThan(1000);
    expect(kept).toEqual(range(0, kept.length));
    const lost = received().flatMap((batch) => batch.counters).map(({ reason, count }) => [reason, count]);
    expect(lost.at(-1)).toEqual(['queue_full', 20_000 - kept.length]);
    expect(healthSent()).toBe(true);
  });

  it('keeps an Observation healthy once a worker loaded its function, also after that worker and a restart', async () => {
    write('src/once-worker.mjs', "import { work } from './work.mjs';\nwork(1);\n");
    write(
      'src/health.mjs',
      `import { once } from 'node:events';
import { StructSDK } from ${sdk};
import { runtime, start, finish } from './app.mjs';
const unhealthy = async (runtime) => {
  await runtime.pollNow();
  return runtime.health.has('binding:obs_work');
};
const report = [await unhealthy(runtime)];
await once(start('./once-worker.mjs'), 'exit');
report.push(await unhealthy(runtime));
const alive = setInterval(() => {}, 1000);
await finish(report);
const again = new StructSDK();
again.init(JSON.parse(process.env.INIT_OPTIONS));
const restarted = globalThis[Symbol.for('struct.observations.runtime/1')].owner;
await restarted.ready;
report.push(await unhealthy(restarted));
const worker = start('./once-worker.mjs');
await once(worker, 'exit');
await again.shutdown(5000);
clearInterval(alive);
console.log(JSON.stringify(report));
`
    );
    const { report } = await run([...FLAGS, 'src/health.mjs']);
    expect(report).toEqual([true, false, false]);
    expect(captured()).toEqual([1, 1]);
  });

  it('adds what it measures to the main thread\'s metrics: from a frozen worker, a terminated one and one that ended', async () => {
    serve('obs_measure', 'obs_timed');
    write(
      'src/measure.mjs',
      `import { workerData } from 'node:worker_threads';
import { work } from './work.mjs';
const { signals, from, then } = workerData;
for (let n = from; n < from + 100; n++) work(n, n % 2 ? 'odd' : 'even');
Atomics.add(signals, 0, 1);
if (then === 'freeze') Atomics.wait(signals, 1, 0);
if (then === 'spin') for (;;);
`
    );
    write(
      'src/metrics.mjs',
      `import { runtime, start, finish } from './app.mjs';
const signals = new Int32Array(new SharedArrayBuffer(8));
const run = (from, then) => start('./measure.mjs', { workerData: { signals, from, then } });
const frozen = run(0, 'freeze'), spinning = run(100, 'spin'), ending = run(200);
while (Atomics.load(signals, 0) < 3) await new Promise((resolve) => setTimeout(resolve, 10));
await spinning.terminate();
await runtime.pollNow();
// Only workers have loaded the function so far.
const healthy = !runtime.health.has('binding:obs_measure') && !runtime.health.has('binding:obs_timed');
const { work } = await import('./work.mjs');
work(300, 'even');
await finish({ healthy });
Atomics.store(signals, 1, 1);
Atomics.notify(signals, 1);
`
    );
    const { report } = await run([...FLAGS, 'src/metrics.mjs']);
    expect(report).toEqual({ healthy: true });
    const totals: Record<string, number> = {};
    for (const { metric, value, attributes } of received().flatMap((batch) => batch.metrics) as any[]) {
      const key = [metric, ...attributes.map((attribute: { string: string }) => attribute.string)].join(' ');
      if ('gauge' in value) totals[key] = Number(value.gauge);
      else totals[key] = (totals[key] ?? 0) + Number(value.count ?? value.sum);
    }
    expect(totals).toEqual({ 'work.calls even': 151, 'work.calls odd': 150, 'work.last': 300, 'work.duration': 301 });
    expect(received().flatMap((batch) => batch.counters)).toEqual([]);
  });

  it('captures through the CommonJS build', async () => {
    serve('obs_commonjs');
    const commonJs = JSON.stringify(built('commonjs/index.js'));
    write('init.cjs', `require(${commonJs}).struct.init(JSON.parse(process.env.INIT_OPTIONS));\n`);
    write('src/work.cjs', "'use strict';\nfunction work(n) { return n + 1; }\nmodule.exports = { work };\n");
    write('src/worker.cjs', "'use strict';\nconst { work } = require('./work.cjs');\nfor (let n = 0; n < 5; n++) work(n);\n");
    write(
      'src/main.cjs',
      `'use strict';
const { once } = require('node:events');
const { Worker } = require('node:worker_threads');
const { struct } = require(${commonJs});
const { work } = require('./work.cjs');
const alive = setInterval(() => {}, 1000);
void (async () => {
  const runtime = globalThis[Symbol.for('struct.observations.runtime/1')].owner;
  await runtime.ready;
  await runtime.pollNow();
  await once(new Worker(require.resolve('./worker.cjs')), 'exit');
  work(5);
  await struct.shutdown(5000);
  clearInterval(alive);
  console.log('{}');
})();
`
    );
    await run(['--require', built('commonjs/observations/preload.js'), '--require', './init.cjs', 'src/main.cjs']);
    expect(captured()).toEqual(range(0, 6));
    expect(healthSent()).toBe(false);
  });
});

describe.runIf(supported)('a worker thread of an app with guards added at build time', () => {
  /** The files Node starts: the main thread's, and those of two workers. Each build leaves them in `src` of its folder. */
  const entries = ['src/built-main', 'src/built-line', 'src/built-init'];
  const input = () => Object.fromEntries(entries.map((entry) => [entry, path.join(app, `${entry}.mjs`)]));
  const bundle = (format: 'esm' | 'cjs') => (outdir: string) =>
    esbuild.build({
      entryPoints: input(), bundle: true, platform: 'node', format, outdir, absWorkingDir: app, external: ['@struct-ai/sdk'],
      banner: format === 'cjs' ? { js: '"use strict";' } : {}, outExtension: { '.js': format === 'cjs' ? '.cjs' : '.mjs' }, plugins: [esbuildPlugin()],
    });

  beforeAll(() => {
    mkdirSync(path.join(app, 'node_modules/@struct-ai'), { recursive: true });
    symlinkSync(packageDir, path.join(app, 'node_modules/@struct-ai/sdk'), 'dir');
    write(
      'src/built-main.mjs',
      `import { once } from 'node:events';
import { Worker } from 'node:worker_threads';
import { struct } from '@struct-ai/sdk';
import { work } from './work.mjs';
struct.init(JSON.parse(process.env.INIT_OPTIONS));
const runtime = globalThis[Symbol.for('struct.observations.runtime/1')].owner;
const alive = setInterval(() => {}, 1000);
void (async () => {
  await runtime.ready;
  await runtime.pollNow();
  for (const file of JSON.parse(process.env.WORKERS)) await once(new Worker(file), 'exit');
  work(20);
  await struct.shutdown(5000);
  clearInterval(alive);
  console.log('{}');
})();
`
    );
    write('src/built-line.mjs', "import '@struct-ai/sdk/observations';\nimport { work } from './work.mjs';\nfor (let n = 0; n < 5; n++) work(n);\n");
    write(
      'src/built-init.mjs',
      `import { struct } from '@struct-ai/sdk';
import { work } from './work.mjs';
struct.init(JSON.parse(process.env.INIT_OPTIONS));
for (let n = 5; n < 10; n++) work(n);
`
    );
  });

  it.each<[string, string, (outdir: string) => unknown]>([
    ['esbuild to ES modules', 'mjs', bundle('esm')],
    ['esbuild to CommonJS', 'cjs', bundle('cjs')],
    ['Rollup, in a chunk of its own', 'mjs', async (dir) => {
      const build = await rollup({ input: input(), external: [/^@struct-ai\//, /^node:/], plugins: [rollupPlugin()] });
      await build.write({ dir, format: 'esm', entryFileNames: '[name].mjs', chunkFileNames: '[name].mjs' });
    }],
    ['struct-sdk transform', 'mjs', (dir) => {
      // It guards compiled files where they are.
      for (const file of ['package.json', 'src']) cpSync(path.join(app, file), path.join(dir, file), { recursive: true });
      execFileSync(process.execPath, [built('esm/bin/struct-sdk.js'), 'transform', 'src'], { cwd: dir, stdio: 'pipe' });
    }],
  ])('captures once its file imports the SDK first: %s', async (name, extension, build) => {
    const outdir = path.join(app, 'built', name.replaceAll(/\W+/g, '-'));
    await build(outdir);
    const [main, ...workers] = entries.map((entry) => path.join(outdir, `${entry}.${extension}`));
    const { stderr } = await run([main], { WORKERS: JSON.stringify(workers) });
    expect(captured()).toEqual([...range(0, 10), 20]);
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
    main, link, load, block, refused, enter: () => work.enter(0, undefined, [1]), exit: (token: number) => token === 0 || work.exit(token, 0, 2),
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

it('captures nothing while its struct.init() names hidden fields that can\'t be used, or has Observations off', () => {
  const { link, load, block, publish, poll, enter, exit, recorded } = workerHere(1);
  onTestFinished(() => { delete link.threads.own; });
  publish('obs_work', 1, ['other']);
  poll();
  for (const [own, expected] of [[{ redaction: null }, []], [{ redaction: ['any'] }, ['work.enter 1']], [{ off: true }, []]] as const) {
    link.threads.own = { off: false, redaction: undefined, traceContext: undefined, ...own };
    exit(enter());
    expect(recorded()).toEqual(expected);
  }
  // The main thread doesn't hear of a function either: its Observation isn't healthy.
  load('more.mjs');
  expect(block.pending()).toBe(0);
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
