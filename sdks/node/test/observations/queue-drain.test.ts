/**
 * How the runtime empties the capture queue: enough events for a batch go without waiting for the
 * tick, a slow server gets fewer and larger batches, and what no bound has room for is counted
 * event by event and reported on the Observation that lost it.
 */
import { AsyncLocalStorage } from 'node:async_hooks';
import { randomBytes } from 'node:crypto';
import { gunzipSync } from 'node:zlib';

import { afterAll, afterEach, expect, it, vi } from 'vitest';

import type { Core } from '../../src/observations/runtime/core/core.js';
import { Delivery } from '../../src/observations/runtime/delivery.js';
import { Health } from '../../src/observations/runtime/health.js';
import { nodeHttp, type HttpResponse } from '../../src/observations/runtime/http.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import { RUNTIME_SYMBOL } from '../../src/observations/runtime/runtime.js';
import { cleanupHarness, compile, decodeAll, ENVIRONMENT, fakeApi, healthLogger, SERVICE } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

afterAll(cleanupHarness);

const file = 'src/queue.ts';
const source = 'export function take(item: { n: number; text: string }) { return item.n; }';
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

const answer = (status: number): HttpResponse => ({ status, headers: {}, body: Buffer.alloc(0), overflow: false });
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

async function fixture(body: unknown = SMALL, receive: () => HttpResponse | Promise<HttpResponse> = () => answer(202)) {
  const records = compile([{ observation: 'queue', definition: body }]);
  const api = await fakeApi();
  api.serve(records, [{ id: 'queue', definitions: [records[0].record.artifact.definition_id] }]);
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
  const { take } = evaluate(guard(source, file).code, file) as { take(item: { n: number; text: string }): number };
  await runtime.pollNow();
  // Only `tickNow` ticks: what else is sent was sent without the timer.
  clearInterval(Reflect.get(runtime, 'tickTimer') as NodeJS.Timeout);
  closers.push(async () => {
    runtime.stop();
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    await api.close();
  });
  let next = 0;
  const text = 'a'.repeat(4_096);
  return {
    api, runtime, health, accepted,
    core: Reflect.get(runtime, 'core') as Core,
    delivery: Reflect.get(runtime, 'delivery') as Delivery,
    capture: (count: number) => {
      for (let i = 0; i < count; i++) take({ n: next++, text });
    },
    captured: () => next,
    decoded: () => accepted.map((batch) => decodeAll(batch, records)),
    /** Each accepted batch's event numbers. */
    batches: () => accepted.map((batch) => decodeAll(batch, records).events.map((event) => Number(event.fields.n.int))),
    counters: () => decodeAll(accepted[accepted.length - 1], records).counters,
  };
}

it('sends 512 waiting events without the tick, and leaves fewer to it', async () => {
  const f = await fixture();
  f.capture(511);
  for (let i = 0; i < 20; i++) await turn();
  expect(f.delivery.queued.batches).toBe(0);
  f.capture(1);
  await until(() => f.accepted.length === 1);
  f.capture(3);
  for (let i = 0; i < 20; i++) await turn();
  expect(f.accepted).toHaveLength(1);
  f.runtime.tickNow();
  await until(() => f.accepted.length === 2);
  expect(f.batches()).toEqual([numbers(512), [512, 513, 514]]);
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

it('sends a slow server fewer, larger batches', async () => {
  const waiting: ((response: HttpResponse) => void)[] = [];
  const f = await fixture(SMALL, () => new Promise((resolve) => waiting.push(resolve)));
  f.capture(512);
  await until(() => waiting.length === 1);
  f.capture(512);
  await until(() => f.delivery.queued.batches === 2);
  for (let i = 0; i < 4; i++) {
    f.capture(512);
    f.runtime.tickNow();
    await turn();
  }
  expect(f.delivery.queued.batches).toBe(2);
  for (let sent = 1; sent <= 3; sent++) {
    await until(() => waiting.length === sent);
    waiting[sent - 1](answer(202));
  }
  await until(() => f.accepted.length === 3);
  const batches = f.batches();
  expect(batches.map((batch) => batch.length)).toEqual([512, 512, 2_048]);
  expect(batches.flat()).toEqual(numbers(3_072));
});

it('sends metric points at once while events wait for a slow server', async () => {
  const waiting: ((response: HttpResponse) => void)[] = [];
  const metric = { type: 'counter', name: 'queue.items', unit: '1', attributes: {}, value: field('n') };
  const f = await fixture({ ...SMALL, emit: { ...SMALL.emit, metrics: [metric] } }, () => new Promise((resolve) => waiting.push(resolve)));
  f.capture(512);
  await until(() => waiting.length === 1);
  f.capture(512);
  await until(() => f.delivery.queued.batches === 2);
  await compressed(f.delivery);
  f.capture(100);
  // The minute's collection, then the tick that finds its points waiting.
  f.core.tick(true);
  f.runtime.tickNow();
  expect(f.delivery.queued.batches).toBe(3);
  expect(f.core.waiting).toBe(100);
  for (let sent = 1; sent <= 4; sent++) {
    await until(() => waiting.length === sent);
    waiting[sent - 1](answer(202));
  }
  await until(() => f.accepted.length === 4);
  const decoded = f.decoded();
  expect(decoded.map((batch) => [batch.events.length, batch.metrics.length])).toEqual([[512, 0], [512, 0], [0, 1], [100, 0]]);
  expect(decoded[2].metrics).toMatchObject([{ metric: 'queue.items', value: { sum: String((1_123 * 1_124) / 2) } }]);
});

it('starts nothing in the async context of the call that filled the batch', async () => {
  const request = new AsyncLocalStorage<string>();
  const seen: unknown[] = [];
  const f = await fixture(SMALL, () => {
    seen.push(request.getStore());
    return answer(202);
  });
  request.run('a request being served', () => f.capture(512));
  await until(() => f.accepted.length === 1);
  expect(seen).toEqual([undefined]);
});

it('flushes everything waiting, past what 32 batches of 512 hold', async () => {
  const f = await fixture();
  f.capture(20_000);
  await f.runtime.forceFlush();
  expect(inOrder(f.batches())).toEqual(numbers(20_000));
});

it('ends a flush at its deadline, whatever still waits for room', async () => {
  const f = await fixture(SMALL, () => new Promise(() => undefined));
  f.capture(512);
  await until(() => f.delivery.queued.batches === 1);
  const room = vi.spyOn(f.delivery, 'hasRoom').mockReturnValue(false);
  f.capture(10);
  const flushed = f.runtime.flushWithin(20);
  room.mockRestore();
  expect(await flushed).toBe(false);
  expect(f.delivery.flushersNow).toBe(0);
  expect(f.core.waiting).toBe(10);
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
  expect(f.health.records).toEqual([
    expect.objectContaining({ key: 'lost:queue_full:queue', reason: 'capacity_rejected', code: 'queue_full', observationId: 'queue' }),
  ]);
  await f.runtime.pollNow();
  expect(f.api.requests.at(-1)?.headers['x-struct-delivery']).toContain(`refused=queue_full:${lost()}`);

  // Once the server answers, one flush sends the full queue and what waited behind it.
  status = 202;
  await f.runtime.forceFlush();
  const arrived = inOrder(f.batches());
  expect(arrived).toHaveLength(f.captured() - lost());
  expect(new Set(arrived).size).toBe(arrived.length);
  expect(f.core.waiting).toBe(0);
  f.capture(1);
  await f.runtime.forceFlush();
  expect(f.counters()).toEqual([expect.objectContaining({ reason: 'queue_full', count: lost() })]);

  // Five minutes after the last loss, the condition clears by itself.
  const now = Date.now();
  Reflect.set(f.runtime.health, 'now', () => now + 5 * 60_000 + 1_000);
  f.runtime.tickNow();
  expect(f.health.records.map((record) => record.reason)).toEqual(['capacity_rejected', 'recovered']);
}, 60_000);

it('counts every event of a batch the server refuses, on its Observation', async () => {
  const f = await fixture(SMALL, () => answer(400));
  f.capture(600);
  await f.runtime.forceFlush();
  expect(f.runtime.coreHealth()!.refused).toEqual({ rejected: 600 });
  f.runtime.tickNow();
  expect(f.health.records).toEqual([
    expect.objectContaining({ key: 'lost:rejected:queue', reason: 'capacity_rejected', code: 'rejected', observationId: 'queue' }),
  ]);
});

it('never drops a batch it had room for, however little gzip saves', async () => {
  const delivery = new Delivery({
    endpoint: 'http://ingest.test', ingestKey: 'sk', userAgent: 'test',
    send: () => new Promise(() => undefined),
  });
  try {
    let offered = 0;
    while (delivery.hasRoom()) {
      delivery.offer(randomBytes(1 << 20));
      offered++;
    }
    expect(offered).toBe(31);
    await compressed(delivery);
    expect(delivery.queued.batches).toBe(offered);
    expect(delivery.queued.bytes).toBeGreaterThan(offered << 20);
    expect(delivery.status.refused).toEqual({});
  } finally {
    delivery.stop();
  }
});
