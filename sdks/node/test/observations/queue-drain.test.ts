/**
 * How the runtime empties the capture queue: enough events for a batch go at once, a slow server gets
 * fewer, larger ones, a flush sends all it started with, and each record lost is counted and reported.
 */
import { AsyncLocalStorage } from 'node:async_hooks';
import { execFile, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { Worker } from 'node:worker_threads';
import { gunzipSync } from 'node:zlib';

import { afterAll, beforeAll, expect, it, onTestFinished, vi } from 'vitest';

import { getObservationsState } from '../../src/global-state.js';
import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import type { EventRecord } from '../../src/observations/runtime/core/codec.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { BATCH_PATH, Delivery } from '../../src/observations/runtime/delivery.js';
import { Health } from '../../src/observations/runtime/health.js';
import { nodeHttp, type HttpResponse } from '../../src/observations/runtime/http.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import { type ModuleRecord, RUNTIME_SYMBOL, type ObservationsRuntime } from '../../src/observations/runtime/runtime.js';
import { WorkerLink } from '../../src/observations/runtime/worker-link.js';
import { type Block, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { RecordWriter } from '../../src/observations/runtime/worker-records.js';
import type { Workers } from '../../src/observations/runtime/workers.js';
import { BLOCK_BYTES, CONTROL_BYTES, freeBlock, peekThreads } from '../../src/observations/worker-threads.js';
import { OtlpSink, decodeLogs, itemsOf } from '../helpers/otlp-sink.js';
import { cleanupHarness, compile, configPackage, decodeAll, ENVIRONMENT, fakeApi, healthLogger, type ObservationEntry, SERVICE } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

const broken = vi.hoisted(() => ({ gzip: false, delays: [] as number[] }));
vi.mock(import('../../src/observations/runtime/primordials.js'), async (original) => {
  const real = await original();
  const gzip = (data: Uint8Array, done: (error: Error | null, out: Buffer) => void) =>
    broken.gzip ? done(new Error('gzip failed'), Buffer.alloc(0)) : setTimeout(() => real.saved.gzip(data, done), broken.delays.pop() ?? 0);
  return { ...real, saved: { ...real.saved, gzip: gzip as typeof real.saved.gzip } };
});
const packageDir = fileURLToPath(new URL('../..', import.meta.url));
beforeAll(() => void execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' }), 180_000);
afterAll(cleanupHarness);

const file = 'queue.ts';
const source = `
export function take(item: { n: number; text: string }) { return item.n; }
export async function hold(until: Promise<void>) { await until; return 1; }`;
const numbers = (count: number, from = 0) => Array.from({ length: count }, (_, i) => from + i);
const field = (name: string) => ({ field: name });
const definition = (attributes: Record<string, unknown>) => ({
  target: { module: '@acme/agent/' + file, symbol: 'take' },
  at: { event: 'enter' },
  capture: { n: { read: "args['item'].n", type: 'int' }, text: { read: "args['item'].text", type: 'string' } },
  emit: { event: { name: 'queue.taken', attributes: { n: field('n'), ...attributes } } },
});
/** An event of a few bytes, and one of eight 4,096-character strings: 31 of those fill a batch, 254 the queue. */
const SMALL = definition({});
const LARGE = definition(Object.fromEntries(numbers(8).map((i) => ['text.' + i, field('text')])));
const counter = (name: string, value: unknown, attributes = {}) => ({ type: 'counter', name, unit: '1', attributes, value });
const counters = (count: number, from = 0) => numbers(count, from).map((i) => counter('queue.m' + i, field('n'), { n: field('n') }));
const paired = { target: SMALL.target, start: { at: SMALL.at }, end: { events: ['return', 'unwind'] } };
const held = (...names: string[]) => ({
  ...paired, target: { ...SMALL.target, symbol: 'hold' },
  on: [{ at: { event: 'return' }, emit: { metrics: names.map((name) => counter(name, 1)) } }],
});

const answer = (status: number, headers = {}): HttpResponse => ({ status, headers, body: Buffer.alloc(0), overflow: false });
const rejected = 'capacity_rejected rejected', abandoned = 'capacity_rejected shutdown_abandoned', recovered = 'recovered shutdown_abandoned';
const each = (observations: string[], report: string) => observations.map((observation) => `${observation} ${report}`);
const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
const until = (done: () => boolean) => vi.waitUntil(done, { timeout: 5_000, interval: 1 });
const compressed = (delivery: Delivery) => Reflect.get(delivery, 'compressingBytes') === 0;

async function fixture(body: unknown = SMALL, receive: (events: () => number[]) => HttpResponse | Promise<HttpResponse> = () => answer(202), others = {}) {
  const records = compile(Object.entries({ queue: body, ...others }).map(([observation, definition]) => ({ observation, definition })));
  const outputs = Object.fromEntries(records.flatMap(({ observation, record }) =>
    (record.encodings as { id: string; definition: { kind: string } }[]).map(({ id, definition }) => [id, `${observation} ${definition.kind}`])));
  const api = await fakeApi();
  /** Each Observation, one named `id@2` as revision 2 of `id` once that is asked for. */
  const observations = (upTo: number) => Object.values(Object.fromEntries(records.flatMap(({ observation, record }): [string, ObservationEntry][] => {
    const [id, revision = 1] = observation.split('@');
    return Number(revision) > upTo ? [] : [[id, { id, revision: Number(revision), definitions: [record.artifact.definition_id] }]];
  })));
  const publish = (upTo: number) => (api.serve(records, observations(upTo)), runtime.pollNow());
  const eventsOf = (batch: Buffer) => decodeAll(batch, records).events.map((event) => Number(event.fields.n.int));
  const accepted: Buffer[] = [];
  const health = healthLogger();
  const { runtime } = startObservations({
    apiKey: 'sk-runtime-test', apiUrl: api.url, endpoint: api.url, service: SERVICE, environment: ENVIRONMENT,
    resource: { 'service.name': SERVICE }, sdkVersion: '0.0.0-dev.1', logger: () => health.logger, env: {}, random: () => 0.5, intervalMs: 60_000,
    send: async (request) => {
      if (request.method === 'GET') return nodeHttp(request);
      const batch = gunzipSync(request.body!), response = await receive(() => eventsOf(batch));
      if (response.status < 300) accepted.push(batch);
      return response;
    },
  }) as { runtime: ObservationsRuntime };
  await runtime.ready;
  const { take, hold } = evaluate(guard(source, file).code, file) as { take(item: { n: number; text: string }): number; hold(until: Promise<void>): Promise<number> };
  await publish(1);
  // Only `tickNow` ticks: what else is sent was sent without the timer.
  clearInterval(Reflect.get(runtime, 'tickTimer') as NodeJS.Timeout);
  let next = 0, elapsed = 0;
  Reflect.set(runtime.health, 'now', () => Date.now() + elapsed);
  const threads = peekThreads()!;
  onTestFinished(async () => {
    runtime.stop();
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    for (let at = CONTROL_BYTES; at < threads.shared.byteLength; at += BLOCK_BYTES) freeBlock(threads.shared, at);
    Object.assign(threads, { readers: Object.create(null), modules: Object.create(null) });
    await api.close();
    Health.resetSharedForTests();
  });
  const decoded = (from = 0) => accepted.slice(from).map((batch) => decodeAll(batch, records));
  return {
    api, eventsOf, runtime, accepted, decoded, publish, hold,
    core: Reflect.get(runtime, 'core') as Core,
    delivery: Reflect.get(runtime, 'delivery') as Delivery,
    capture: (count: number, text = 'a'.repeat(4_096)) => {
      for (let i = 0; i < count; i++) take({ n: next++, text });
    },
    captured: () => next,
    health,
    /** What captures in a worker thread, here in this one: that waits in shared memory until the runtime reads it. */
    worker: (thread: number, module = '@acme/agent/' + file, untold = 0, told = true) => {
      const { sites } = (Reflect.get(runtime, 'modules') as ModuleRecord[])[0];
      const link = new WorkerLink(threads, thread), core = new Core(() => null);
      if (!told) Reflect.set(link, 'tell', () => undefined);
      link.module(module, file, sites, []);
      const block = Reflect.get(link, 'block') as Block;
      block.announce(untold);
      core.passOn = new RecordWriter(block);
      expect(core.configure({ resource: [] })).toBeNull();
      const loaded = core.registerModule(module, { sites });
      const { payload, ...size } = configPackage(records, observations(1));
      expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'r' }, ...size })), payload)).toBeNull();
      const [reference] = core.bind(loaded, sites.length);
      return (count: number, text = 'a'.repeat(4_096)) => {
        for (let i = 0; i < count; i++) core.exit(core.enter(reference, undefined, [{ n: next++, text }], next), 0, undefined, next);
      };
    },
    /** Starts a call, serves a revision meanwhile, and returns what ends the call. */
    holdThrough: async (revision: number) => {
      const { promise, resolve } = Promise.withResolvers<void>();
      const call = hold(promise);
      await publish(revision);
      return () => (resolve(), call);
    },
    batches: () => accepted.map(eventsOf),
    /** The losses the last accepted batch reports, by whose they were. */
    counters: () => Object.fromEntries(decoded(-1)[0].counters.map((lost) => [`${outputs[lost.encoding_id]} ${lost.reason}`, lost.count])),
    /** Flushes, that many minutes later for health, and tells what health reports by the next tick. */
    reports: async (minutes = 0) => {
      elapsed += minutes * 60_000;
      await runtime.forceFlush();
      runtime.tickNow();
      return health.records.splice(0).map((record) => `${record.observationId} ${record.reason} ${record.code}`).sort();
    },
  };
}

it('sends 512 waiting events without the tick, and leaves fewer to it', async () => {
  const request = new AsyncLocalStorage<string>(), contexts: unknown[] = [];
  const f = await fixture(SMALL, () => (contexts.push(request.getStore()), answer(202)));
  f.capture(3);
  f.runtime.tickNow();
  f.capture(511);
  await until(() => f.accepted.length === 1);
  for (let i = 0; i < 20; i++) await turn();
  expect(f.delivery.queued.batches).toBe(0);
  request.run('a request being served', () => f.capture(1));
  await until(() => f.accepted.length === 2);
  expect(f.batches()).toEqual([numbers(3), numbers(512, 3)]);
  // Nothing starts in the async context of the call that filled the batch.
  expect(contexts).toEqual([undefined, undefined]);
});

it('packs at most one batch a pass of the event loop, of at most 4,096 events', async () => {
  const f = await fixture();
  const drain = vi.spyOn(f.core, 'drain');
  f.capture(9_000);
  expect(drain).not.toHaveBeenCalled();
  for (let pass = 1; pass <= 6; pass++) {
    drain.mockClear();
    await turn();
    expect(drain.mock.calls.length).toBeLessThanOrEqual(1);
  }
  await until(() => f.accepted.length === 3);
  // Batches compress side by side, so a small one can pass a large one on its way out.
  expect(f.batches().sort((a, b) => a[0] - b[0])).toEqual([numbers(4_096), numbers(4_096, 4_096), numbers(808, 8_192)]);
});

it('sends a slow server fewer, larger batches, but metric points at once', async () => {
  const server = Promise.withResolvers<HttpResponse>(), receive = vi.fn(() => server.promise);
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: [counter('queue.items', field('n'))] } }, receive);
  f.capture(512);
  await until(() => receive.mock.calls.length === 1);
  f.capture(512);
  await until(() => f.delivery.queued.batches === 2 && compressed(f.delivery));
  for (let i = 0; i < 4; i++) {
    f.capture(512);
    f.runtime.tickNow();
    await turn();
  }
  expect(f.delivery.queued.batches).toBe(2);
  // Each minute's collection, then the tick that finds its points waiting.
  for (let minute = 1; minute <= 2; minute++) {
    f.core.tick(true);
    f.runtime.tickNow();
    expect(f.delivery.queued.batches).toBe(2 + minute);
    await until(() => compressed(f.delivery));
    f.capture(1);
  }
  expect(f.core.waiting).toBe(2_050);
  // A flush's points go behind the events that already waited at the last collection.
  const flush = f.runtime.forceFlush();
  server.resolve(answer(202));
  await flush;
  const decoded = f.decoded();
  expect(decoded.map((batch) => [batch.events.length, batch.metrics.length])).toEqual([[512, 0], [512, 0], [0, 1], [0, 1], [2_050, 0], [0, 1]]);
  expect(decoded[2].metrics).toMatchObject([{ metric: 'queue.items', value: { sum: String((3_071 * 3_072) / 2) } }]);
  expect(f.batches().flat()).toEqual(numbers(3_074));
});

it.each([
  ['events', SMALL, 0],
  ['events and metric points, some of an earlier interval,', { ...SMALL, emit: { ...SMALL.emit, metrics: counters(1) } }, 1_500 + 2_001],
])('ends a flush once its %s have arrived, while a later batch gets no answer', async (_, body, points) => {
  const server = Promise.withResolvers<HttpResponse>();
  const f = await fixture(body, (events) => (events()[0] >= 8_192 ? new Promise(() => undefined) : server.promise));
  f.capture(1_500);
  f.core.tick(true);
  f.capture(6_692);
  // The later batch is ready to be packed at once, and its compression is faster.
  broken.delays.push(50);
  const flush = f.runtime.forceFlush();
  f.capture(4_096);
  await until(() => f.core.waiting === 0 && compressed(f.delivery));
  server.resolve(answer(202));
  await flush;
  expect(f.batches().flat()).toEqual(numbers(8_192));
  // An interval has 2,000 series at most, and one for all the values past that.
  expect(f.decoded().flatMap((batch) => batch.metrics)).toHaveLength(points);
  expect(f.delivery.queued.batches).toBe(1);
});

it('ends a flush once all that waited when it started has arrived, whatever is captured meanwhile', async () => {
  const f = await fixture(SMALL, () => { f.capture(1); return answer(202); }, Object.fromEntries([0, 8, 16, 24, 32].map((from) => ['points.' + from, { ...SMALL, emit: { metrics: counters(8, from) } }])));
  // Forty counters of 2,000 series each: 157 batches, and the send queue holds 64. Then ten more in the next interval.
  f.capture(2_000);
  f.core.tick(true);
  f.capture(10);
  await f.runtime.forceFlush();
  const covered = f.decoded().flatMap((batch) => batch.metrics).filter(({ attributes }) => Number((attributes as { int: string }[])[0].int) < 2_010);
  expect(covered).toHaveLength(80_400);
  expect(new Set(covered.map((point) => JSON.stringify(point))).size).toBe(80_400);
  expect(f.batches().flat().slice(0, 2_010)).toEqual(numbers(2_010));
}, 60_000);

it('ends a flush once all that worker threads captured before it has arrived, though the queue had no room for it', async () => {
  const workers: ((count: number) => void)[] = [];
  const f = await fixture(LARGE, (events) => {
    if (events()[0] >= 262) return new Promise(() => undefined);
    for (const capture of workers) capture(2);
    return answer(202);
  });
  for (const thread of [1, 2]) workers.push(f.worker(thread));
  f.capture(254);
  for (const capture of workers) capture(4);
  expect(f.core.hasRoom).toBe(false);
  await f.runtime.forceFlush();
  expect(f.batches().flat().slice(0, 262)).toEqual(numbers(262));
  expect(f.captured()).toBeGreaterThan(f.batches().flat().length);
});

it('covers with each flush all that worker threads captured before that one started', async () => {
  // The second flush's own batch gets a late answer.
  const f = await fixture(LARGE, (events) => new Promise((resolve) => setTimeout(resolve, events().includes(267) ? 200 : 0, answer(202))));
  const workers = [f.worker(1), f.worker(2)];
  f.capture(254);
  workers[0](7);
  const first = f.runtime.forceFlush();
  workers[1](7);
  await f.runtime.forceFlush();
  expect(f.batches().flat().sort((a, b) => a - b)).toEqual(numbers(268));
  await first;
});

it('reports what a worker thread could not pass on, and one without memory, before the flush that sends such reports', async () => {
  const f = await fixture(LARGE);
  // There is room for seven.
  f.worker(1)(9);
  new WorkerMemory(peekThreads()!).unserved();
  f.runtime.prepareFlush();
  expect(f.health.records.map(({ observationId, code }) => [observationId, code])).toEqual([['queue', 'queue_full'], ['', 'worker_threads_not_captured']]);
  await f.runtime.forceFlush();
  expect(f.counters()).toEqual({ 'queue event queue_full': 2 });
});

it('takes what worker threads pass on in steps of 512 messages, one a pass of the event loop, until none is left', async () => {
  const f = await fixture(), threads = peekThreads()!, offer = vi.spyOn(f.core, 'offer');
  const workers = [f.worker(1), f.worker(2)], loading = new WorkerLink(threads, 3);
  for (const capture of workers) capture(1_000);
  for (let i = 0; i < 1_500; i++) loading.module('file ' + i, file, [], []);
  const steps: number[] = [], step = () => steps.push(offer.mock.calls.splice(0).length);
  // The first reading comes at once, but no other before the next pass, however many workers end or call.
  for (let i = 0; i < 3; i++) threads.onEnded!();
  for (step(); steps.length < 20; step()) await turn();
  expect(Math.max(...steps)).toBeLessThanOrEqual(512);
  expect(steps.reduce((sum, count) => sum + count)).toBe(2_000);
  expect(Object.keys(threads.modules)).toHaveLength(1_501);
  await f.runtime.forceFlush();
  expect(f.batches().flat().sort((x, y) => x - y)).toEqual(numbers(2_000));
  const read = vi.spyOn(Reflect.get(f.runtime, 'workers') as Workers, 'read');
  // Nor does it look again while the queue has no room.
  vi.spyOn(f.core, 'hasRoom', 'get').mockReturnValue(false);
  for (const readings of [0, 1]) {
    for (let i = 0; i < 20; i++) await turn();
    expect(read).toHaveBeenCalledTimes(readings);
    workers[0](1);
    threads.onEnded!();
  }
});

it('answers worker threads at once, but only ten times a second while the queue has no room: still soon enough for all they measure', async () => {
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: counters(1) } }), capture = f.worker(1), memory = new WorkerMemory(peekThreads()!);
  const read = vi.spyOn(Reflect.get(f.runtime, 'workers') as Workers, 'read'), measured = vi.spyOn(f.core, 'measureWorkers');
  const room = vi.spyOn(f.core, 'hasRoom', 'get').mockReturnValue(false);
  const calls = async (count: number) => {
    capture(count);
    for (let i = 0; i < 50; i++) {
      memory.callMain();
      await turn();
    }
  };
  const from = performance.now();
  // The worker has room for 2,900 different values.
  for (let round = 1; round <= 3; round++) {
    await calls(1_500);
    await until(() => measured.mock.calls.length === round * 1_500);
  }
  expect(read.mock.calls.length).toBeLessThan((performance.now() - from) / 90 + 2);
  expect(f.core.waiting).toBe(0);
  room.mockRestore();
  read.mockClear();
  await calls(100);
  expect(read.mock.calls.length).toBeGreaterThan(10);
  await f.runtime.forceFlush();
  expect(f.batches().flat()).toEqual(numbers(4_600));
  expect(f.runtime.coreHealth()!.refused.queue_full).toBeUndefined();
});

it('reads a worker thread that captured little, though another one always has more than a step takes', async () => {
  const f = await fixture(), much = f.worker(1), little = f.worker(2), offer = vi.spyOn(f.core, 'offer');
  little(1);
  for (let step = 0; step < 3; step++) {
    much(600);
    if (step === 0) f.runtime.tickNow();
    else await turn();
  }
  const times = offer.mock.calls.map(([record]) => (record as EventRecord).time);
  expect(times.length).toBeLessThan(1_800);
  // That of the first event of all.
  expect(times).toContain(1);
});

it('adds what worker threads measured about 512 series at a time, one thread after the other', async () => {
  const f = await fixture({ ...SMALL, emit: { metrics: counters(1) } }), measured = vi.spyOn(f.core, 'measureWorkers');
  const steps: number[] = [], step = () => steps.push(measured.mock.calls.splice(0).length);
  const workers = [f.worker(1), f.worker(2)];
  for (let tick = 0; tick < 2; tick++) {
    for (const measure of workers) measure(600);
    f.runtime.tickNow();
    step();
  }
  await turn();
  step();
  // The second tick went on with the thread that the first one left, which had measured twice by then.
  expect(steps).toEqual([600, 1_200, 600]);
  // A flush takes it all.
  for (const measure of workers) measure(600);
  await f.runtime.forceFlush();
  const sums = f.decoded().flatMap((batch) => batch.metrics).map(({ value }) => Number((value as { sum: string }).sum));
  expect(sums.reduce((sum, value) => sum + value)).toBe((3_599 * 3_600) / 2);
});

// A worker has room for seven large events or 6,000 small ones, and for 2,900 different values of a metric.
it.each([[2, 600], [1, 1_400], [3, 1_000], [5, 600], [1, 2_700], [0, 1_400]])('loses nothing to the size of a step when each worker thread captures %i large events and %i others a turn', async (large, small) => {
  const metrics = counters(1), f = await fixture({ ...LARGE, emit: large > 0 ? { ...LARGE.emit, metrics } : { metrics } });
  const workers = [1, 2, 3].map((thread) => f.worker(thread));
  for (let turns = 0; turns < 5; turns++) {
    for (const capture of workers) {
      capture(large);
      capture(small, '');
    }
    f.runtime.tickNow();
  }
  await f.runtime.forceFlush();
  // More different values than a metric keeps apart are still added up.
  expect(f.runtime.coreHealth()!.refused.queue_full).toBeUndefined();
});

it('reads and frees the memory of worker threads that ended together in as many steps, without the tick', async () => {
  const f = await fixture({ ...SMALL, emit: { metrics: counters(1) } }), threads = peekThreads()!, memory = new WorkerMemory(threads);
  const measured = vi.spyOn(f.core, 'measureWorkers'), readings = vi.spyOn(Reflect.get(f.runtime, 'workers') as Workers, 'readMetrics');
  const workers = numbers(3).map(() => new Worker('setInterval(() => undefined, 1_000)', { eval: true }));
  await Promise.all(workers.map((worker) => once(worker, 'online')));
  for (const { threadId } of workers) f.worker(threadId)(600);
  // As if this thread were busy until all of them have ended.
  const onEnded = threads.onEnded!;
  threads.onEnded = () => undefined;
  await Promise.all(workers.map((worker) => worker.terminate()));
  threads.onEnded = onEnded;
  onEnded();
  await until(() => numbers(3).every((i) => memory.block(i).owner === 0));
  const starts = readings.mock.invocationCallOrder, series = measured.mock.invocationCallOrder;
  const steps = starts.map((from, i) => series.filter((at) => at > from && at < (starts[i + 1] ?? Infinity)).length);
  expect(steps.filter((count) => count > 0)).toEqual([600, 600, 600]);
});

it('stops capture after ten errors in the SDK, in this thread and worker threads together', async () => {
  const f = await fixture(), shared = new WorkerMemory(peekThreads()!);
  Reflect.set(f.runtime, 'faults', 6);
  for (const left of [1, 0]) {
    shared.faults(left === 0 ? 1 : 3);
    f.runtime.tickNow();
    expect(f.health.records.map(({ code }) => code)).toEqual(left === 0 ? ['repeated_faults'] : []);
  }
});

it('takes all that an ended worker thread left once the queue has room for it, and only then gives its memory to the next', async () => {
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: counters(1) } }), block = new WorkerMemory(peekThreads()!).block(0);
  const captureAndEnd = async (count: number) => {
    const thread = new Worker('setInterval(() => undefined, 1_000)', { eval: true });
    await once(thread, 'online');
    f.worker(thread.threadId)(count);
    await thread.terminate();
  };
  await captureAndEnd(1);
  expect(block.owner).toBe(0);
  const room = vi.spyOn(f.core, 'hasRoom', 'get').mockReturnValue(false);
  await captureAndEnd(3);
  expect(block.owner).not.toBe(0);
  room.mockRestore();
  await f.runtime.forceFlush();
  expect(block.owner).toBe(0);
  expect(f.batches().flat()).toEqual(numbers(4));
  expect(f.decoded().flatMap((batch) => batch.metrics)).toHaveLength(4);
});

const module = '@acme/agent/src/job.ts';
const job = { ...SMALL, target: { ...SMALL.target, module }, emit: { metrics: counters(1) } };

it('keeps what a worker thread measured until it has read of that function, not of all that thread loaded', async () => {
  const f = await fixture(LARGE, undefined, { job });
  f.capture(254);
  // The queue has no room, so the message about the module waits too. The worker never gets to the one about the next.
  f.worker(1, module, 1)(3);
  f.runtime.tickNow();
  await f.runtime.forceFlush();
  expect(f.runtime.coreHealth()!.refused).toEqual({});
  expect(f.decoded().flatMap((batch) => batch.metrics).map(({ value }) => value)).toEqual([254, 255, 256].map((n) => ({ sum: String(n) })));
});

it('knows a function from the worker thread that loaded it, until this thread loads it too', async () => {
  const f = await fixture(SMALL, undefined, { job });
  f.worker(1, module)(1);
  // As if this thread had loaded no file with functions.
  Reflect.set(f.runtime, 'modules', []);
  f.runtime.prepareFlush();
  expect(f.health.records.map(({ code }) => code)).not.toContain('no_transform_active');
  const { take } = evaluate(guard(source, 'src/job.ts').code, 'src/job.ts') as { take(item: { n: number; text: string }): number };
  take({ n: 7, text: '' });
  await f.runtime.forceFlush();
  expect(f.decoded().flatMap((batch) => batch.metrics).map(({ value }) => value)).toEqual([{ sum: '0' }, { sum: '7' }]);
  const workers = Reflect.get(f.runtime, 'workers') as Workers;
  for (let i = 0; i < 20_001; i++) workers.module('file ' + i, 0, '');
  expect(Object.keys(peekThreads()!.modules)).toHaveLength(20_000);
});

it('counts what a worker thread measured as lost once the app stops, when it never got to tell of that function', async () => {
  const f = await fixture(SMALL, undefined, { job });
  f.worker(1, module, 0, false)(3);
  await f.runtime.forceFlush();
  expect(f.runtime.coreHealth()!.refused).toEqual({});
  f.runtime.quiesce();
  f.runtime.reportUnsent();
  expect(f.runtime.coreHealth()!.refused).toEqual({ metric_unregistered: 3 });
});

it('reports the last value a worker thread measured before the app stopped, when it is lost', async () => {
  const f = await fixture({ ...SMALL, emit: { metrics: counters(1) } }, () => answer(400));
  f.worker(1)(1);
  f.runtime.quiesce();
  expect(await f.reports()).toEqual([`queue ${rejected}`]);
});

it('waits in a flush, up to its deadline, for room that an earlier runtime still takes', async () => {
  const f = await fixture();
  // Batches that a stopped runtime is still compressing count in the whole process until that ends.
  const earlier = (getObservationsState().compressions = { batches: 64, bytes: 0 });
  setTimeout(() => (earlier.batches = 0), 200);
  f.capture(10);
  expect(await f.runtime.flushWithin(20)).toBe(false);
  expect([f.delivery.flushersNow, f.accepted.length, f.runtime.reportUnsent()]).toEqual([0, 0, true]);
  expect(await f.reports()).toEqual(['queue ' + abandoned]);
  expect(f.batches()).toEqual([numbers(10)]);
});

it('keeps events while the send queue is full, then counts and reports each one it cannot keep', async () => {
  let status = 503, attempts = 0;
  const f = await fixture(LARGE, () => (attempts++, answer(status)));
  const lost = () => f.runtime.coreHealth()!.refused.queue_full ?? 0;
  while (lost() === 0) {
    f.capture(16);
    await turn();
    // Capture stops ten seconds after the last poll.
    if (f.captured() % 320 === 0) await f.runtime.pollNow();
    expect(f.captured()).toBeLessThan(4_000);
  }
  expect(f.core.waiting).toBe(254);
  // A loss shows for five minutes, and a later one for five more.
  attempts = 0;
  expect(await f.reports()).toEqual(['queue capacity_rejected queue_full']);
  // That flush ended when the server refused it, with everything still kept.
  expect(attempts).toBeLessThanOrEqual(2);
  expect(f.delivery.queued.batches).toBe(64);
  f.capture(1);
  await f.reports(4);
  expect(await f.reports(4)).toEqual(['queue capacity_rejected queue_full']);
  await f.runtime.pollNow();
  expect(f.api.requests.at(-1)?.headers['x-struct-delivery']).toContain(`refused=queue_full:${lost()}`);
  // Once the server answers, one flush sends the full queue and what waited behind it.
  status = 202;
  expect(await f.reports(1)).toEqual(['queue recovered queue_full']);
  const arrived = f.batches().flat();
  expect(arrived).toHaveLength(f.captured() - lost());
  expect(new Set(arrived).size).toBe(arrived.length);
  expect(f.counters()).toEqual({ 'queue event queue_full': lost() });
}, 60_000);

it.each([
  ['its retries run out', 'retry_budget', () => answer(503)],
  ['the server asks for a wait past its budget', 'retry_budget', () => answer(503, { 'retry-after': '120' })],
  ['the server refuses it', 'rejected', () => answer(400)],
  ['it cannot be encoded', 'encode_failed', () => answer(202)],
  ['it cannot be compressed', 'encode_failed', () => answer(202)],
])('counts each record of a lost batch once, on its own Observation, when %s', async (how, code, respond) => {
  let failing = true, clock = 0;
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: counters(1) } }, () => (failing ? respond() : answer(202)), {
    twin: { ...SMALL, emit: { metrics: counters(1) } },
    work: { ...paired, emit: { span: { name: 'work', kind: 'internal', parent: 'current' } } },
    held: held('queue.before'), 'held@2': held('queue.after'),
  });
  // A call that ends after an edit to its Observation has a batch reserved for its point.
  await (await f.holdThrough(2))();
  expect(f.delivery.queued.batches).toBe(1);
  Reflect.set(f.delivery, 'monotonic', () => clock);
  Object.assign(Reflect.get(f.delivery, 'options') as object, { sleep: async (ms: number) => void (clock += ms) });
  const header = Reflect.get(f.core, 'header') as { schemaUrl: string };
  if (how === 'it cannot be encoded') header.schemaUrl = 'x'.repeat(1 << 20);
  broken.gzip = how === 'it cannot be compressed';
  f.capture(5);
  await f.runtime.forceFlush();
  await until(() => f.delivery.queued.batches === 0);
  failing = broken.gzip = false;
  header.schemaUrl = '';
  // The edit itself stopped one binding while its call ran.
  expect(f.runtime.coreHealth()!.refused).toEqual({ binding_stopped: 1, [code]: 16 });
  expect(f.delivery.status.refused).toEqual({});
  expect(f.delivery.queued.bytes + f.delivery.flushersNow).toBe(0);
  expect(getObservationsState().compressions).toEqual({ batches: 0, bytes: 0 });
  f.capture(1);
  const all = ['held', 'queue', 'twin', 'work'];
  expect(await f.reports()).toEqual(each(all, 'capacity_rejected ' + code));
  // `queue` and `twin` declare the same metric, so its points are both's.
  expect(f.counters()).toEqual({ [`queue event ${code}`]: 5, [`twin metric ${code}`]: 5, [`work span ${code}`]: 5, [`held metric ${code}`]: 1 });
  expect(await f.reports(5)).toEqual(each(all, 'recovered ' + code));
});

it('reports a lost metric point on each Observation that recorded into it, and on none that had stopped', async () => {
  const metric = { ...SMALL, emit: { metrics: counters(1) } };
  const f = await fixture(metric, () => answer(400), {
    early: metric, 'early@2': held('queue.early'), 'early@3': held('queue.edited'), late: metric, 'late@4': held('queue.late'),
  });
  f.capture(1);
  // `early` stops recording with a value not collected yet.
  await f.publish(2);
  expect(await f.reports()).toEqual(each(['early', 'late', 'queue'], rejected));
  await f.reports(5);
  // `late` stops with none, while the last value of `early` waits in another metric.
  await (await f.holdThrough(3))();
  await f.publish(4);
  f.capture(1);
  expect(await f.reports()).toEqual(each(['early', 'queue'], rejected));
});

it.each(['records', 'records nothing'])('reports a late metric point on all who could record into it, when another Observation has its metric and %s', async (heir) => {
  const f = await fixture(SMALL, () => answer(400), {
    first: held('queue.shared'), 'first@2': SMALL, 'second@2': held('queue.shared'), 'second@3': SMALL,
    'third@3': held('queue.shared', 'queue.spare'), 'third@4': SMALL,
    'new@5': { ...SMALL, emit: { metrics: counters(1) } }, 'heir@5': held('queue.shared'),
  });
  const endFirst = await f.holdThrough(2), endSecond = await f.holdThrough(3), endThird = await f.holdThrough(4);
  f.core.tick(true);
  await endFirst();
  expect(await f.reports()).toEqual(each(['first'], rejected));
  await f.reports(5);
  await endSecond();
  // As if there were 998 other metrics: two new ones push out the two kept for these calls.
  Reflect.set(f.core, 'instrumentCount', 998);
  await f.publish(5);
  if (heir === 'records') await f.hold(turn());
  await endThird();
  expect(await f.reports()).toEqual(each(['heir', 'second', 'third'], rejected));
  await f.reports(5);
  await f.hold(turn());
  expect(await f.reports()).toEqual(each(['heir'], rejected));
  expect(f.runtime.coreHealth()!.refused.rejected).toBe(3);
});

it('counts a batch refused after the capture core has stopped', async () => {
  const f = await fixture(SMALL, () => {
    (Reflect.get(f.runtime, 'fail') as (code: string) => void).call(f.runtime, 'repeated_faults');
    return answer(400);
  });
  f.capture(512);
  await until(() => f.delivery.status.refused.rejected === 512);
});

it.skipIf(!supportsLoadTimeTransform(process.versions.node)).each<[string, { then?: string; actions?: string[] }, number, string[], boolean?]>([
  ['exits by itself and Struct accepts them', {}, 0, []],
  ['exits by itself and Struct refuses them', { then: '400' }, 0, [rejected]],
  ['exits by itself and Struct never answers', { then: 'hang' }, 0, [abandoned]],
  ['calls shutdown() and Struct accepts them', {}, 4_000, []],
  ['calls shutdown() and Struct refuses them', { then: '400' }, 4_000, [rejected]],
  // The first answer goes to the captures: `shutdown()` sends them before logs and spans.
  ['calls shutdown() and Struct takes them the second time', { actions: ['503'] }, 4_000, [abandoned, recovered]],
  ['calls shutdown() and Struct never answers', { actions: ['hang'] }, 4_000, [abandoned]],
  ['calls shutdown() and Struct answers just in time', { actions: ['ok:3.4'] }, 4_000, [abandoned, recovered]],
  // The whole object: OpenTelemetry's exporters call `now` on the one they loaded with.
  ['replaces `performance` with one that throws and exits by itself', {}, 0, ['last log'], true],
  ['replaces `performance` with one that throws and calls shutdown()', {}, 4_000, ['last log'], true],
])('has sent the last events or reported their loss when an app %s', async (_, answers, timeout, reports, replaces) => {
  const { api, eventsOf } = await fixture();
  const ingest = await OtlpSink.start(answers);
  const app = mkdtempSync(tmpdir() + '/struct-exit-');
  onTestFinished(() => (rmSync(app, { recursive: true }), ingest.close()));
  writeFileSync(app + '/package.json', '{"name":"@acme/agent"}');
  writeFileSync(app + '/' + file, source);
  const { stdout } = await promisify(execFile)(process.execPath, ['--import', packageDir + 'dist/esm/start.js', '--input-type=module', '-e', `
    import { struct } from '${packageDir}dist/esm/index.js';
    import { take } from './${file}';
    const { owner } = globalThis[Symbol.for('struct.observations.runtime/1')];
    const alive = setInterval(() => {}, 1_000);
    await owner.ready;
    await owner.pollNow();
    for (let n = 0; n < 10; n++) take({ n, text: '' });
    struct.getTracer().startSpan('checkout').end();
    const last = Date.now();
    process.once('exit', () => console.log(Date.now() - last));
    if (${replaces}) {
      struct.getLogger().emit({ body: 'last log' });
      globalThis.performance = { now() { throw new Error('replaced'); } };
    }
    if (${timeout} > 0) await struct.shutdown(${timeout});
    clearInterval(alive);
  `], { cwd: app, env: { PATH: process.env.PATH, STRUCT_INGEST_KEY: 'sk-v1.synthetic.test', STRUCT_INGEST_URL: ingest.endpoint,
    STRUCT_API_URL: api.url, OTEL_SERVICE_NAME: SERVICE, OTEL_RESOURCE_ATTRIBUTES: `deployment.environment.name=${ENVIRONMENT}` } });
  // Exit has two seconds of its own. The half second more is for a busy machine.
  expect(Number(stdout)).toBeLessThan((timeout || 2_000) + 500);
  const batches = ingest.to(BATCH_PATH).map(({ body }) => eventsOf(gunzipSync(body)));
  expect(batches).toEqual(Array(answers.actions?.[0] === '503' ? 2 : 1).fill(numbers(10)));
  expect(ingest.to('/v1/traces')).toHaveLength(1);
  const logs = ingest.to('/v1/logs').flatMap(({ body }) => itemsOf(decodeLogs(body)));
  expect(logs.map(({ body, attributes }) => body ?? `${attributes['struct.observations.reason']} ${attributes['struct.observations.code']}`)).toEqual(reports);
});

it('never drops a batch it had room for, however little gzip saves', async () => {
  const delivery = new Delivery({ endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test', send: () => new Promise(() => undefined) });
  onTestFinished(() => delivery.stop());
  while (delivery.hasRoom()) delivery.offer(randomBytes(1 << 20));
  await until(() => compressed(delivery));
  expect(delivery.queued.bytes).toBeGreaterThan(31 << 20);
  expect(delivery.status.refused).toEqual({});
});
