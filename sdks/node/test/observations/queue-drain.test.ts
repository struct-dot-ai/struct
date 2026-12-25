/**
 * How the runtime empties the capture queue: enough events for a batch go without waiting for the
 * tick, a slow server gets fewer and larger batches, a flush ends only with all it started with sent,
 * and each record lost is counted and reported on its own Observation, as the app stops too.
 */
import { AsyncLocalStorage } from 'node:async_hooks';
import { execFile, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { gunzipSync } from 'node:zlib';

import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest';

import { getObservationsState } from '../../src/global-state.js';
import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import { Core } from '../../src/observations/runtime/core/core.js';
import { BATCH_PATH, Delivery } from '../../src/observations/runtime/delivery.js';
import { Health } from '../../src/observations/runtime/health.js';
import { nodeHttp, type HttpResponse } from '../../src/observations/runtime/http.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import { type ModuleRecord, RUNTIME_SYMBOL, type ObservationsRuntime } from '../../src/observations/runtime/runtime.js';
import { WorkerLink } from '../../src/observations/runtime/worker-link.js';
import { RecordWriter } from '../../src/observations/runtime/worker-records.js';
import { BLOCK_BYTES, CONTROL_BYTES, freeBlock, HEADER_WORDS, peekThreads } from '../../src/observations/worker-threads.js';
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

const file = 'src/queue.ts';
const source = `
export function take(item: { n: number; text: string }) { return item.n; }
export async function hold(until: Promise<void>) { await until; return 1; }`;
const field = (name: string) => ({ field: name });
const definition = (attributes: Record<string, unknown>) => ({
  target: { module: '@acme/agent/' + file, symbol: 'take' },
  at: { event: 'enter' },
  capture: { n: { read: "args['item'].n", type: 'int' }, text: { read: "args['item'].text", type: 'string' } },
  emit: { event: { name: 'queue.taken', attributes: { n: field('n'), ...attributes } } },
});
/** An event of a few bytes, and one of eight 4,096-character strings: 31 of those fill a batch, 254 the queue. */
const SMALL = definition({});
const LARGE = definition(Object.fromEntries(Array.from({ length: 8 }, (_, i) => ['text.' + i, field('text')])));
const counters = (count: number, from = 0) => Array.from({ length: count }, (_, i) =>
  ({ type: 'counter', name: 'queue.m' + (from + i), unit: '1', attributes: { n: field('n') }, value: field('n') }));
const paired = { target: SMALL.target, start: { at: SMALL.at }, end: { events: ['return', 'unwind'] } };
const held = (...names: string[]) => ({
  ...paired, target: { ...SMALL.target, symbol: 'hold' },
  on: [{ at: { event: 'return' }, emit: { metrics: names.map((name) => ({ type: 'counter', name, unit: '1', attributes: {}, value: 1 })) } }],
});

const answer = (status: number, headers = {}): HttpResponse => ({ status, headers, body: Buffer.alloc(0), overflow: false });
const rejected = 'capacity_rejected rejected', abandoned = 'capacity_rejected shutdown_abandoned', recovered = 'recovered shutdown_abandoned';
const each = (observations: string[], report: string) => observations.map((observation) => `${observation} ${report}`);
const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
const until = (done: () => boolean) => vi.waitUntil(done, { timeout: 5_000, interval: 1 });
const numbers = (count: number) => Array.from({ length: count }, (_, i) => i);
const compressed = (delivery: Delivery) => Reflect.get(delivery, 'compressingBytes') === 0;

const closers: (() => Promise<void>)[] = [];
afterEach(async () => {
  for (const close of closers.splice(0)) await close();
  Health.resetSharedForTests();
});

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
  const serve = (upTo: number) => api.serve(records, observations(upTo));
  serve(1);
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
  await runtime.pollNow();
  // Only `tickNow` ticks: what else is sent was sent without the timer.
  clearInterval(Reflect.get(runtime, 'tickTimer') as NodeJS.Timeout);
  let next = 0, elapsed = 0;
  Reflect.set(runtime.health, 'now', () => Date.now() + elapsed);
  const threads = peekThreads()!;
  closers.push(async () => {
    runtime.stop();
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    for (let at = CONTROL_BYTES; at < threads.shared.byteLength; at += BLOCK_BYTES) freeBlock(new Int32Array(threads.shared, at, HEADER_WORDS));
    threads.readers = Object.create(null) as typeof threads.readers;
    await api.close();
  });
  const decoded = (from = 0) => accepted.slice(from).map((batch) => decodeAll(batch, records));
  const publish = (upTo: number) => (serve(upTo), runtime.pollNow());
  return {
    api, records, runtime, accepted, decoded, publish, hold,
    core: Reflect.get(runtime, 'core') as Core,
    delivery: Reflect.get(runtime, 'delivery') as Delivery,
    capture: (count: number, text = 'a'.repeat(4_096)) => {
      for (let i = 0; i < count; i++) take({ n: next++, text });
    },
    captured: () => next,
    /** What captures in a worker thread, here in this one: that waits in shared memory until the runtime reads it. */
    worker: (thread: number, module = '@acme/agent/' + file) => {
      const { sites } = (Reflect.get(runtime, 'modules') as ModuleRecord[])[0];
      const link = new WorkerLink(threads, thread), core = new Core(() => null);
      link.module(module, file, sites, []);
      core.passOn = new RecordWriter(link.memory.block(thread - 1));
      expect(core.configure({ resource: [] })).toBeNull();
      const [reference] = core.bind(core.registerModule(module, { sites }), sites.length);
      const { payload, ...size } = configPackage(records, observations(1));
      expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'r' }, ...size })), payload)).toBeNull();
      return (count: number, text = 'a'.repeat(4_096)) => {
        for (let i = 0; i < count; i++) core.exit(core.enter(core.bind(1, sites.length)[0], undefined, [{ n: next++, text }], next), 0, undefined, next);
      };
    },
    /** Starts a call, serves a revision meanwhile, and returns what ends the call. */
    holdThrough: async (revision: number) => {
      const { promise, resolve } = Promise.withResolvers<void>();
      const call = hold(promise);
      await publish(revision);
      return () => (resolve(), call);
    },
    /** Each accepted batch's event numbers. */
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
  f.capture(511);
  for (let i = 0; i < 20; i++) await turn();
  expect(f.delivery.queued.batches).toBe(0);
  request.run('a request being served', () => f.capture(1));
  await until(() => f.accepted.length === 1);
  f.capture(3);
  for (let i = 0; i < 20; i++) await turn();
  expect(f.accepted).toHaveLength(1);
  f.runtime.tickNow();
  await until(() => f.accepted.length === 2);
  expect(f.batches()).toEqual([numbers(512), [512, 513, 514]]);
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
  const batches = f.batches().sort((a, b) => a[0] - b[0]);
  expect(batches.map((batch) => batch.length)).toEqual([4_096, 4_096, 808]);
  expect(batches.flat()).toEqual(numbers(9_000));
});

it('sends a slow server fewer, larger batches, but metric points at once', async () => {
  const server = Promise.withResolvers<HttpResponse>(), receive = vi.fn(() => server.promise);
  const metric = { type: 'counter', name: 'queue.items', unit: '1', attributes: {}, value: field('n') };
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: [metric] } }, receive);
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

it('keeps what a worker thread measured until it has read which functions that thread loaded', async () => {
  const module = '@acme/agent/src/job.ts';
  const f = await fixture(LARGE, undefined, { job: { ...SMALL, target: { ...SMALL.target, module }, emit: { metrics: counters(1) } } });
  f.capture(254);
  // The queue has no room, so the message about the module waits too.
  f.worker(1, module)(3);
  f.runtime.tickNow();
  await f.runtime.forceFlush();
  expect(f.runtime.coreHealth()!.refused).toEqual({});
  expect(f.decoded().flatMap((batch) => batch.metrics).map(({ value }) => value)).toEqual([254, 255, 256].map((n) => ({ sum: String(n) })));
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
  const earlier = (getObservationsState().compressions ??= { batches: 0, bytes: 0 });
  earlier.batches = 64;
  setTimeout(() => (earlier.batches = 0), 200);
  f.capture(10);
  expect(await f.runtime.flushWithin(20)).toBe(false);
  expect([f.delivery.flushersNow, f.accepted.length]).toEqual([0, 0]);
  await f.runtime.forceFlush();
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
  // Nothing was dropped after it left the capture queue.
  expect(f.delivery.status.refused).toEqual({});
  // A flush the server refuses ends, with everything still kept.
  attempts = 0;
  await f.runtime.forceFlush();
  expect(attempts).toBeLessThanOrEqual(2);
  expect(f.delivery.queued.batches).toBe(64);
  // A loss shows for five minutes, and a later one for five more.
  expect(await f.reports()).toEqual(['queue capacity_rejected queue_full']);
  f.capture(1);
  await f.reports(4);
  expect(await f.reports(4)).toEqual(['queue capacity_rejected queue_full']);
  await f.runtime.pollNow();
  expect(f.api.requests.at(-1)?.headers['x-struct-delivery']).toContain(`refused=queue_full:${lost()}`);
  // Once the server answers, one flush sends the full queue and what waited behind it.
  status = 202;
  await f.runtime.forceFlush();
  expect(f.core.waiting).toBe(0);
  f.capture(1);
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
  // Each call ends after its Observation was edited.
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

it.skipIf(!supportsLoadTimeTransform(process.versions.node)).each<[string, { then?: string; actions?: string[] }, number, string[]]>([
  ['exits by itself and Struct accepts them', {}, 0, []],
  ['exits by itself and Struct refuses them', { then: '400' }, 0, [rejected]],
  ['exits by itself and Struct never answers', { then: 'hang' }, 0, [abandoned]],
  ['calls shutdown() and Struct accepts them', {}, 4_000, []],
  ['calls shutdown() and Struct refuses them', { then: '400' }, 4_000, [rejected]],
  // The first answer goes to the captures: `shutdown()` sends them before logs and spans.
  ['calls shutdown() and Struct takes them the second time', { actions: ['503'] }, 4_000, [abandoned, recovered]],
  ['calls shutdown() and Struct never answers', { actions: ['hang'] }, 4_000, [abandoned]],
  ['calls shutdown() and Struct answers just in time', { actions: ['ok:3.4'] }, 4_000, [abandoned, recovered]],
])('has sent the last events or reported their loss when an app %s', async (_, answers, timeout, reports) => {
  const { api, records } = await fixture();
  const ingest = await OtlpSink.start(answers);
  const app = mkdtempSync(tmpdir() + '/struct-exit-');
  closers.push(() => ingest.close(), async () => rmSync(app, { recursive: true }));
  mkdirSync(app + '/src');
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
    const last = performance.now();
    process.once('exit', () => console.log(performance.now() - last));
    if (${timeout} > 0) await struct.shutdown(${timeout});
    clearInterval(alive);
  `], { cwd: app, env: { PATH: process.env.PATH, STRUCT_INGEST_KEY: 'sk-v1.synthetic.test', STRUCT_INGEST_URL: ingest.endpoint,
    STRUCT_API_URL: api.url, OTEL_SERVICE_NAME: SERVICE, OTEL_RESOURCE_ATTRIBUTES: `deployment.environment.name=${ENVIRONMENT}` } });
  // Exit has two seconds of its own. The half second more is for a busy machine.
  expect(Number(stdout)).toBeLessThan((timeout || 2_000) + 500);
  const batches = ingest.to(BATCH_PATH).map(({ body }) => decodeAll(gunzipSync(body), records).events.map((event) => Number(event.fields.n.int)));
  expect(batches).toEqual(Array(answers.actions?.[0] === '503' ? 2 : 1).fill(numbers(10)));
  expect(ingest.to('/v1/traces')).toHaveLength(1);
  const logs = ingest.to('/v1/logs').flatMap(({ body }) => itemsOf(decodeLogs(body)));
  expect(logs.map(({ attributes }) => `${attributes['struct.observations.reason']} ${attributes['struct.observations.code']}`)).toEqual(reports);
});

it('never drops a batch it had room for, however little gzip saves', async () => {
  const delivery = new Delivery({ endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test', send: () => new Promise(() => undefined) });
  closers.push(async () => delivery.stop());
  while (delivery.hasRoom()) delivery.offer(randomBytes(1 << 20));
  await until(() => compressed(delivery));
  expect(delivery.queued.batches).toBe(31);
  expect(delivery.queued.bytes).toBeGreaterThan(31 << 20);
  expect(delivery.status.refused).toEqual({});
});
