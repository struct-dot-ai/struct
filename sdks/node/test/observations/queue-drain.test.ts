/**
 * How the runtime empties the capture queue: enough events for a batch go without waiting for the
 * tick, a slow server gets fewer and larger batches, a flush ends only with all it started with
 * sent, and what can't be kept or delivered is counted record by record and reported on the
 * Observation that lost it, as the app stops too.
 */
import { AsyncLocalStorage } from 'node:async_hooks';
import { execFile, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { gunzipSync } from 'node:zlib';

import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest';

import { getObservationsState } from '../../src/global-state.js';
import { supportsLoadTimeTransform } from '../../src/observations/load-hook.js';
import type { Core } from '../../src/observations/runtime/core/core.js';
import { BATCH_PATH, Delivery } from '../../src/observations/runtime/delivery.js';
import { Health } from '../../src/observations/runtime/health.js';
import { nodeHttp, type HttpResponse } from '../../src/observations/runtime/http.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import { RUNTIME_SYMBOL } from '../../src/observations/runtime/runtime.js';
import { OtlpSink, decodeLogs, itemsOf } from '../helpers/otlp-sink.js';
import { cleanupHarness, compile, decodeAll, ENVIRONMENT, fakeApi, healthLogger, SERVICE } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

const broken = vi.hoisted(() => ({ gzip: false }));
vi.mock(import('../../src/observations/runtime/primordials.js'), async (original) => {
  const real = await original();
  const gzip = (data: Uint8Array, done: (error: Error | null, out: Buffer) => void) =>
    broken.gzip ? done(new Error('gzip failed'), Buffer.alloc(0)) : real.saved.gzip(data, done);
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
const held = (name: string) => ({
  ...paired, target: { ...SMALL.target, symbol: 'hold' },
  on: [{ at: { event: 'return' }, emit: { metrics: [{ type: 'counter', name, unit: '1', attributes: {}, value: 1 }] } }],
});

const answer = (status: number, headers = {}): HttpResponse => ({ status, headers, body: Buffer.alloc(0), overflow: false });
const turn = () => new Promise<void>((resolve) => setImmediate(resolve));
const numbers = (count: number) => Array.from({ length: count }, (_, i) => i);
const compressed = (delivery: Delivery) => until(() => Reflect.get(delivery, 'compressingBytes') === 0);
/** Batches compress side by side, so a small one can pass a large one on its way out. */
const inOrder = (batches: number[][]) => batches.flat().sort((a, b) => a - b);

async function until(done: () => boolean): Promise<void> {
  for (let i = 0; !done(); i++) {
    if (i === 5_000) throw new Error('timed out');
    await new Promise((resolve) => setTimeout(resolve, 1));
  }
}

const closers: (() => Promise<void>)[] = [];
afterEach(async () => {
  for (const close of closers.splice(0)) await close();
  Health.resetSharedForTests();
});

async function fixture(body: unknown = SMALL, receive: () => HttpResponse | Promise<HttpResponse> = () => answer(202), others = {}) {
  const records = compile(Object.entries({ queue: body, ...others }).map(([observation, definition]) => ({ observation, definition })));
  const outputs = Object.fromEntries(records.flatMap(({ observation, record }) =>
    (record.encodings as { id: string; definition: { kind: string } }[]).map(({ id, definition }) => [id, `${observation} ${definition.kind}`])));
  const api = await fakeApi();
  /** Serves each Observation, one named `id@2` as revision 2 of `id` once that is asked for. */
  const publish = (upTo: number) => api.serve(records, Object.values(Object.fromEntries(records.flatMap(({ observation, record }) => {
    const [id, revision = 1] = observation.split('@');
    return Number(revision) > upTo ? [] : [[id, { id, revision: Number(revision), definitions: [record.artifact.definition_id] }]];
  }))));
  publish(1);
  const accepted: Buffer[] = [];
  const health = healthLogger();
  const started = startObservations({
    apiKey: 'sk-runtime-test', apiUrl: api.url, endpoint: api.url, service: SERVICE, environment: ENVIRONMENT,
    resource: { 'service.name': SERVICE }, sdkVersion: '0.0.0-dev.1', logger: () => health.logger, env: {},
    random: () => 0.5, intervalMs: 60_000,
    send: async (request) => {
      if (request.method === 'GET') return nodeHttp(request);
      const response = await receive();
      if (response.status < 300) accepted.push(gunzipSync(request.body!));
      return response;
    },
  });
  if (!('runtime' in started)) throw new Error(started.notStarted);
  const { runtime } = started;
  await runtime.ready;
  const { take, hold } = evaluate(guard(source, file).code, file) as { take(item: { n: number; text: string }): number; hold(until: Promise<void>): Promise<number> };
  await runtime.pollNow();
  // Only `tickNow` ticks: what else is sent was sent without the timer.
  clearInterval(Reflect.get(runtime, 'tickTimer') as NodeJS.Timeout);
  closers.push(async () => {
    runtime.stop();
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    await api.close();
  });
  let next = 0;
  return {
    api, runtime, health, accepted, publish, hold,
    core: Reflect.get(runtime, 'core') as Core,
    delivery: Reflect.get(runtime, 'delivery') as Delivery,
    capture: (count: number, text = 'a'.repeat(4_096)) => {
      for (let i = 0; i < count; i++) take({ n: next++, text });
    },
    captured: () => next,
    decoded: () => accepted.map((batch) => decodeAll(batch, records)),
    /** Each accepted batch's event numbers. */
    batches: () => accepted.map((batch) => decodeAll(batch, records).events.map((event) => Number(event.fields.n.int))),
    /** The losses the last accepted batch reports, by whose they were. */
    counters: () => Object.fromEntries(decodeAll(accepted[accepted.length - 1], records).counters.map((lost) =>
      [`${outputs[lost.encoding_id]} ${lost.reason}`, lost.count])),
    reports: () => health.records.map((record) => `${record.observationId} ${record.reason} ${record.code}`),
    /** Ticks once five minutes have passed, when losses no longer show. */
    later: () => {
      const now = Date.now();
      Reflect.set(runtime.health, 'now', () => now + 5 * 60_000 + 1_000);
      runtime.tickNow();
    },
  };
}

it('sends 512 waiting events without the tick, and leaves fewer to it', async () => {
  const request = new AsyncLocalStorage<string>();
  const contexts: unknown[] = [];
  const f = await fixture(SMALL, () => {
    contexts.push(request.getStore());
    return answer(202);
  });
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
    const before = drain.mock.calls.length;
    await turn();
    expect(drain.mock.calls.length - before).toBeLessThanOrEqual(1);
  }
  await until(() => f.accepted.length === 3);
  const batches = f.batches();
  expect(batches.map((batch) => batch.length).sort((a, b) => b - a)).toEqual([4_096, 4_096, 808]);
  expect(inOrder(batches)).toEqual(numbers(9_000));
});

it('sends a slow server fewer, larger batches, but metric points at once', async () => {
  const waiting: ((response: HttpResponse) => void)[] = [];
  const metric = { type: 'counter', name: 'queue.items', unit: '1', attributes: {}, value: field('n') };
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: [metric] } }, () => new Promise((resolve) => waiting.push(resolve)));
  f.capture(512);
  await until(() => waiting.length === 1);
  f.capture(512);
  await until(() => f.delivery.queued.batches === 2);
  await compressed(f.delivery);
  for (let i = 0; i < 4; i++) {
    f.capture(512);
    f.runtime.tickNow();
    await turn();
  }
  expect(f.delivery.queued.batches).toBe(2);
  // The minute's collection, then the tick that finds its points waiting.
  f.core.tick(true);
  f.runtime.tickNow();
  expect(f.delivery.queued.batches).toBe(3);
  expect(f.core.waiting).toBe(2_048);
  for (let sent = 1; sent <= 4; sent++) {
    await until(() => waiting.length === sent);
    waiting[sent - 1](answer(202));
  }
  await until(() => f.accepted.length === 4);
  const decoded = f.decoded();
  expect(decoded.map((batch) => [batch.events.length, batch.metrics.length])).toEqual([[512, 0], [512, 0], [0, 1], [2_048, 0]]);
  expect(decoded[2].metrics).toMatchObject([{ metric: 'queue.items', value: { sum: String((3_071 * 3_072) / 2) } }]);
  expect(f.batches().flat()).toEqual(numbers(3_072));
});

it('ends a flush once all that waited when it started has arrived, whatever is captured meanwhile', async () => {
  // Forty counters of 2,000 series each: 157 batches, and the send queue holds 64.
  const f = await fixture(SMALL, async () => {
    f.capture(1);
    await new Promise((resolve) => setTimeout(resolve, 2));
    return answer(202);
  }, Object.fromEntries([0, 8, 16, 24, 32].map((from) => ['points.' + from, { ...SMALL, emit: { metrics: counters(8, from) } }])));
  f.capture(2_000);
  await f.runtime.forceFlush();
  const decoded = f.decoded();
  const points = decoded.flatMap((batch) => batch.metrics.map((point) => JSON.stringify(point)));
  expect(points).toHaveLength(80_000);
  expect(new Set(points).size).toBe(80_000);
  expect(decoded.flatMap((batch) => batch.events).slice(0, 2_000).map((event) => Number(event.fields.n.int))).toEqual(numbers(2_000));
}, 60_000);

it('flushes the current metric interval too when the one before is still going out', async () => {
  const f = await fixture({ ...SMALL, emit: { metrics: counters(1) } });
  f.capture(10);
  f.core.tick(true);
  f.capture(10);
  await f.runtime.forceFlush();
  expect(f.decoded().map((batch) => batch.metrics.length)).toEqual([10, 10]);
});

it('waits in a flush, up to its deadline, for room that an earlier runtime still takes', async () => {
  const f = await fixture();
  // Batches that a stopped runtime is still compressing count in the whole process until that ends.
  const earlier = (getObservationsState().compressions ??= { batches: 0, bytes: 0 });
  earlier.batches = 64;
  closers.push(async () => void (earlier.batches = 0));
  f.capture(10);
  expect(await f.runtime.flushWithin(20)).toBe(false);
  expect(f.delivery.flushersNow).toBe(0);
  const flushed = f.runtime.forceFlush();
  await new Promise((resolve) => setTimeout(resolve, 30));
  expect(f.core.waiting).toBe(10);
  earlier.batches = 0;
  await flushed;
  expect(f.batches()).toEqual([numbers(10)]);
});

it('keeps events while the send queue is full, then counts and reports each one it cannot keep', async () => {
  let status = 503;
  let attempts = 0;
  const f = await fixture(LARGE, () => {
    attempts++;
    return answer(status);
  });
  const lost = () => f.runtime.coreHealth()!.refused.queue_full ?? 0;
  while (lost() === 0) {
    f.capture(16);
    await turn();
    // Capture stops ten seconds after the last poll.
    if (f.captured() % 320 === 0) await f.runtime.pollNow();
    expect(f.captured()).toBeLessThan(4_000);
  }
  expect(f.delivery.queued.batches).toBe(64);
  expect(f.core.waiting).toBe(254);
  // Nothing was dropped after it left the capture queue.
  expect(f.delivery.status.refused).toEqual({});

  // A flush the server refuses ends, with everything still kept.
  const before = attempts;
  await f.runtime.forceFlush();
  expect(attempts - before).toBeLessThanOrEqual(2);
  expect(f.delivery.queued.batches).toBe(64);

  f.runtime.tickNow();
  expect(f.reports()).toEqual(['queue capacity_rejected queue_full']);
  await f.runtime.pollNow();
  expect(f.api.requests.at(-1)?.headers['x-struct-delivery']).toContain(`refused=queue_full:${lost()}`);

  // Once the server answers, one flush sends the full queue and what waited behind it.
  status = 202;
  await f.runtime.forceFlush();
  expect(f.core.waiting).toBe(0);
  f.capture(1);
  await f.runtime.forceFlush();
  const arrived = inOrder(f.batches());
  expect(arrived).toHaveLength(f.captured() - lost());
  expect(new Set(arrived).size).toBe(arrived.length);
  expect(f.counters()).toEqual({ 'queue event queue_full': lost() });

  f.later();
  expect(f.reports()).toEqual(['queue capacity_rejected queue_full', 'queue recovered queue_full']);
}, 60_000);

it.each([
  ['its retries run out', 'retry_budget', () => answer(503)],
  ['the server asks for a wait past its budget', 'retry_budget', () => answer(503, { 'retry-after': '120' })],
  ['the server refuses it', 'rejected', () => answer(400)],
  ['it cannot be encoded', 'encode_failed', () => answer(202)],
  ['it cannot be compressed', 'encode_failed', () => answer(202)],
])('counts each record of a lost batch once, on its own Observation, when %s', async (how, code, respond) => {
  let failing = true;
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: counters(1) } }, () => (failing ? respond() : answer(202)), {
    twin: { ...SMALL, emit: { metrics: counters(1) } },
    work: { ...paired, emit: { span: { name: 'work', kind: 'internal', parent: 'current' } } },
    held: held('queue.before'), 'held@2': held('queue.after'),
  });
  // A call that ends after an edit to its Observation has a batch reserved for its point.
  const end = Promise.withResolvers<void>();
  const call = f.hold(end.promise);
  f.publish(2);
  await f.runtime.pollNow();
  end.resolve();
  await call;
  expect(f.delivery.queued.batches).toBe(1);
  let clock = 0;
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
  await f.runtime.forceFlush();
  // `queue` and `twin` declare the same metric, so its points are both's.
  expect(f.counters()).toEqual({ [`queue event ${code}`]: 5, [`twin metric ${code}`]: 5, [`work span ${code}`]: 5, [`held metric ${code}`]: 1 });
  const each = (reason: string) => ['held', 'queue', 'twin', 'work'].map((observation) => `${observation} ${reason} ${code}`);
  expect(f.reports().sort()).toEqual(each('capacity_rejected'));
  f.later();
  expect(f.reports().slice(4).sort()).toEqual(each('recovered'));
});

it('reports a lost metric point on each Observation that recorded into it, and on none that had stopped', async () => {
  let status = 400;
  const metric = { ...SMALL, emit: { metrics: counters(1) } };
  const f = await fixture(metric, () => answer(status), { early: metric, 'early@2': held('queue.early'), late: metric, 'late@3': held('queue.late') });
  const flush = async () => {
    await f.runtime.forceFlush();
    f.runtime.tickNow();
  };
  f.capture(1);
  // `early` stops recording with a value not collected yet, `late` with none.
  f.publish(2);
  await f.runtime.pollNow();
  await flush();
  expect(f.reports().sort()).toEqual(['early', 'late', 'queue'].map((observation) => `${observation} capacity_rejected rejected`));
  f.publish(3);
  await f.runtime.pollNow();
  f.later();
  f.capture(1);
  await flush();
  expect(f.reports().slice(6)).toEqual(['queue capacity_rejected rejected']);
  status = 202;
  f.capture(1);
  await flush();
  expect(f.counters()).toEqual({ 'late metric rejected': 2 });
});

it('counts a batch refused after the capture core has stopped', async () => {
  const waiting: ((response: HttpResponse) => void)[] = [];
  const f = await fixture(SMALL, () => new Promise((resolve) => waiting.push(resolve)));
  f.capture(512);
  await until(() => waiting.length === 1);
  (Reflect.get(f.runtime, 'fail') as (code: string) => void).call(f.runtime, 'repeated_faults');
  waiting[0](answer(400));
  await until(() => f.delivery.queued.batches === 0);
  expect(f.delivery.status.refused).toEqual({ rejected: 512 });
});

const abandoned = 'capacity_rejected shutdown_abandoned', recovered = 'recovered shutdown_abandoned';
it.skipIf(!supportsLoadTimeTransform(process.versions.node)).each<[string, string[], number, string[]]>([
  ['exits by itself and Struct accepts them', ['ok'], 0, []],
  ['exits by itself and Struct refuses them', ['400'], 0, ['capacity_rejected rejected']],
  ['exits by itself and Struct never answers', ['hang'], 0, [abandoned]],
  ['calls shutdown() and Struct accepts them', ['ok'], 4_000, []],
  ['calls shutdown() and Struct refuses them', ['400'], 4_000, ['capacity_rejected rejected']],
  ['calls shutdown() and Struct takes them the second time', ['503', 'ok'], 4_000, [abandoned, recovered]],
  ['calls shutdown() and Struct never answers', ['hang'], 4_000, [abandoned]],
  ['calls shutdown() and Struct answers just in time', ['ok:3.4'], 4_000, [abandoned, recovered]],
])('has sent the last events or reported their loss when an app %s', async (_, actions, timeout, reports) => {
  const records = compile([{ observation: 'queue', definition: SMALL }]);
  const api = await fakeApi();
  api.serve(records, [{ id: 'queue', definitions: [records[0].record.artifact.definition_id] }]);
  const ingest = await OtlpSink.start();
  ingest.scripts.set(BATCH_PATH, [...actions]);
  const app = mkdtempSync(join(tmpdir(), 'struct-exit-'));
  closers.push(() => api.close(), () => ingest.close(), async () => rmSync(app, { recursive: true }));
  mkdirSync(join(app, 'src'));
  writeFileSync(join(app, 'package.json'), '{"name":"@acme/agent"}');
  writeFileSync(join(app, file), source);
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
  expect(batches).toEqual(actions.map(() => numbers(10)));
  expect(ingest.to('/v1/traces')).toHaveLength(1);
  const logs = ingest.to('/v1/logs').flatMap(({ body }) => itemsOf(decodeLogs(body)));
  expect(logs.map(({ attributes }) => `${attributes['struct.observations.reason']} ${attributes['struct.observations.code']}`)).toEqual(reports);
});

it('never drops a batch it had room for, however little gzip saves', async () => {
  const delivery = new Delivery({ endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test', send: () => new Promise(() => undefined) });
  closers.push(async () => delivery.stop());
  let offered = 0;
  for (; delivery.hasRoom(); offered++) delivery.offer(randomBytes(1 << 20));
  expect(offered).toBe(31);
  await compressed(delivery);
  expect(delivery.queued.batches).toBe(offered);
  expect(delivery.queued.bytes).toBeGreaterThan(offered << 20);
  expect(delivery.status.refused).toEqual({});
});
