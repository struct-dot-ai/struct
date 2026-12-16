import { afterAll, expect, it, vi } from 'vitest';

import { startObservations } from '../../src/observations/runtime/index.js';
import { RUNTIME_SYMBOL } from '../../src/observations/runtime/runtime.js';
import type { Core, Frame } from '../../src/observations/runtime/core/core.js';
import { Delivery } from '../../src/observations/runtime/delivery.js';
import { type Clocks, FRESHNESS_MS } from '../../src/observations/runtime/freshness.js';
import { nodeHttp, type HttpSend } from '../../src/observations/runtime/http.js';
import { cleanupHarness, compile, decodeAll, ENVIRONMENT, fakeApi, healthLogger, SERVICE } from './runtime-harness.js';
import type { ObservationEntry } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

afterAll(cleanupHarness);

const file = 'src/held-metrics.ts';
const target = { module: '@acme/agent/' + file, symbol: 'held' };
const source = `
export async function held(value: { units: number }, inside?: () => Promise<void>) {
  if (inside) await inside();
  return value;
}
`;
const definition = (name: string, event = true, cumulative = false, type = 'int') => ({
  target, start: { at: { event: 'enter' } }, end: { events: ['return', 'unwind'] },
  on: [{ at: { event: 'return' }, capture: { units: { read: "result['units']", type } },
    emit: {
      ...(event ? { event: { name: name + '.event', attributes: {} } } : {}),
      metrics: [
        { type: type === 'int' ? 'counter' : 'up_down_counter', name, unit: '1', attributes: {}, value: { field: 'units' } },
        ...(cumulative ? [{ type: 'up_down_counter', name: name + '.cumulative', unit: '1', attributes: {}, value: { field: 'units' } }] : []),
      ],
    },
  }],
});

async function fixture(
  before: unknown = definition('held.original'),
  after: unknown = definition('held.edited'),
  send?: HttpSend,
  clocks?: Clocks,
  observationRedactAttributes?: readonly string[],
) {
  const records = compile([{ observation: 'before', definition: before }, { observation: 'after', definition: after }]);
  const api = await fakeApi();
  const serve = (i: number, override: Partial<ObservationEntry> = {}) => api.serve(records, [{
    id: 'held', revision: i + 1, definitions: [records[i].record.artifact.definition_id], ...override,
  }]);
  serve(0);
  const started = startObservations({
    apiKey: 'sk-runtime-test', apiUrl: api.url, endpoint: api.url, service: SERVICE, environment: ENVIRONMENT,
    resource: { 'service.name': SERVICE }, sdkVersion: '0.0.0-dev.1',
    logger: () => healthLogger().logger, env: {}, intervalMs: 60_000, send, clocks, observationRedactAttributes,
  });
  if (!('runtime' in started)) throw new Error(started.notStarted);
  const { runtime } = started;
  await runtime.ready;
  const { held } = evaluate(guard(source, file).code, file) as {
    held(value: { units: number; key?: string; secret?: string; safe?: string }, inside?: () => Promise<void>): Promise<{ units: number }>;
  };
  await runtime.pollNow();
  const delivery = Reflect.get(runtime, 'delivery') as Delivery;
  const core = Reflect.get(runtime, 'core') as Core;
  return { api, held, runtime, serve, delivery, core, read: () => api.batches.map(batch => decodeAll(batch, records)),
    close: async () => {
      runtime.stop();
      delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
      await api.close();
    },
  };
}

it('keeps the original metric value at a still-authorized return, without emitting the old event', async () => {
  const f = await fixture();
  const { held, runtime, serve, delivery } = f;
  try {
    await held({ units: 3 });
    await runtime.forceFlush();
    const latch = Promise.withResolvers<void>();
    const result = { units: 7 };
    const pending = held(result, () => latch.promise);
    expect(runtime.retained().invocations).toBe(1);
    serve(1);
    await runtime.pollNow();
    latch.resolve();
    expect(await pending).toBe(result);
    result.units = 19;
    expect(delivery.queued).toMatchObject({ batches: 1 });
    await held({ units: 11 });
    await runtime.forceFlush();
    const batches = f.read();
    expect(batches.flatMap(b => b.events).map(e => e.event)).toEqual(['held.original.event', 'held.edited.event']);
    const metrics = batches.flatMap(b => b.metrics);
    expect(metrics).toHaveLength(3);
    expect(metrics.filter(m => m.metric === 'held.original').map(m => m.value)).toEqual([{ sum: '3' }, { sum: '7' }]);
    expect(metrics.filter(m => m.metric === 'held.edited').map(m => m.value)).toEqual([{ sum: '11' }]);
  } finally {
    await f.close();
  }
});

it('binds a metric value from the pair start and keeps the return cut and encoded attribute order', async () => {
  const before = {
    ...definition('held.inherited', false),
    start: { at: { event: 'enter' }, capture: {
      units: { read: "args['value'].units", type: 'int' },
      key: { read: "args['value'].key", type: 'string' },
    } },
    on: [{ at: { event: 'return' }, capture: { final: { read: 'result.units', type: 'int' } },
      emit: { metrics: [{ type: 'gauge', name: 'held.inherited', unit: '1', value: { field: 'units' },
        attributes: { 'a.final': { field: 'final' }, 'z.key': { field: 'key' } } }] },
    }],
  };
  const f = await fixture(before);
  try {
    const gate = Promise.withResolvers<void>();
    const arg = { units: 7, key: 'original' };
    const call = f.held(arg, () => gate.promise);
    arg.units = 19;
    arg.key = 'changed';
    gate.resolve();
    expect(await call).toBe(arg);
    const collect = vi.spyOn(f.core as unknown as { collect(at: number): void }, 'collect');
    await f.runtime.forceFlush();
    const cut = Reflect.get(f.core, 'wallBase') as bigint;
    expect(collect).toHaveBeenCalledTimes(1);
    const points = f.read().flatMap(batch => batch.metrics);
    expect(points).toMatchObject([{
      metric: 'held.inherited', value: { gauge: '7' },
      attributes: [{ int: '19' }, { string: 'original' }],
      time_ns: (cut + BigInt(Math.round(collect.mock.calls[0][0]))).toString(),
    }]);
    expect(f.runtime.coreHealth()?.selections[0]).toMatchObject({ outcome: 'selected', unbound: null });
  } finally {
    await f.close();
  }
});

it.each([true, false])('checks a retired conditional read only after delivery grants credit (%s)', async credit => {
  const original = definition('held.conditional');
  const before = { ...original, on: original.on.map(rule => ({
    ...rule,
    when: { present: { path: 'result.key' } },
    capture: { units: { read: { if: { present: { path: 'result.units' } }, then: 'result.units', else: { literal: 0 } }, type: 'int' } },
    emit: { ...rule.emit, metrics: rule.emit.metrics.map(metric => ({
      ...metric, when: { not: { is_null: { path: 'result.units' } } },
    })) },
  })) };
  const sent = Promise.withResolvers<void>();
  const ack = Promise.withResolvers<void>();
  const f = await fixture(before, definition('held.edited'), async request => {
    if (!credit && request.url.endsWith('/v1/observations/batches')) {
      sent.resolve();
      await ack.promise;
    }
    return nodeHttp(request);
  });
  try {
    await f.held({ units: 3, key: 'ready' });
    const flushing = f.runtime.forceFlush();
    if (credit) await flushing;
    else await sent.promise;
    const latch = Promise.withResolvers<void>();
    const value = { units: 7, key: 'ready' };
    const pending = f.held(value, () => latch.promise);
    const frame = f.core.open(f.core.tokens(false)[0]) as Frame;
    const rule = frame.bound[0].ret![0];
    const when = rule.when!;
    const reserved: number[] = [];
    rule.when = (fields, scope) => {
      reserved.push(f.delivery.queued.batches);
      return when(fields, scope);
    };
    const reader = vi.spyOn(rule, 'captureMetric');
    f.serve(1);
    await f.runtime.pollNow();
    latch.resolve();
    expect(await pending).toBe(value);
    value.units = 19;
    if (credit) {
      expect(reserved).toEqual([1]);
      expect(reader).toHaveBeenCalled();
    } else {
      expect(reserved).toEqual([]);
      expect(reader).not.toHaveBeenCalled();
    }
    ack.resolve();
    await flushing;
    await f.runtime.forceFlush();
    const batches = f.read();
    expect(batches.flatMap(batch => batch.events).map(event => event.event)).toEqual(['held.conditional.event']);
    expect(batches.flatMap(batch => batch.metrics).map(point => point.value)).toEqual(credit ? [{ sum: '3' }, { sum: '7' }] : [{ sum: '3' }]);
  } finally {
    ack.resolve();
    await f.close();
  }
});

it('keeps an idle retired delta and cumulative series through a cut, preserving original timestamps', async () => {
  const f = await fixture(definition('held.original', false, true), definition('held.edited', false));
  const { held, runtime, serve, api, delivery } = f;
  try {
    await held({ units: 3 });
    await runtime.forceFlush();
    const first = f.read().flatMap(batch => batch.metrics) as { metric: string; start_ns: string; time_ns: string; value: unknown }[];
    expect(first.map(point => point.value)).toEqual([{ sum: '3' }, { sum: '3' }]);
    api.batches.length = 0;
    const latch = Promise.withResolvers<void>();
    const pending = held({ units: 7 }, () => latch.promise);
    serve(1);
    await runtime.pollNow();
    await runtime.forceFlush();
    expect(api.batches).toHaveLength(0);
    await held({ units: 11 });
    const before = delivery.queued;
    expect(before).toEqual({ batches: 0, bytes: 0 });
    latch.resolve();
    expect(await pending).toEqual({ units: 7 });
    expect(delivery.queued.batches).toBe(1);
    expect(delivery.queued.bytes).toBeGreaterThan(0);
    await runtime.forceFlush();
    const last = f.read().flatMap(batch => batch.metrics) as typeof first;
    expect(last.map(point => [point.metric, point.value])).toEqual([
      ['held.edited', { sum: '11' }], ['held.original', { sum: '7' }], ['held.original.cumulative', { sum: '10' }],
    ]);
    expect(last[2].start_ns).toBe(first[1].start_ns);
    expect(last[1].start_ns > first[0].time_ns).toBe(true);
    expect(last[0].time_ns).toBe(last[2].time_ns);
  } finally {
    await f.close();
  }
});

it('folds ordinary prefix, late value, and ordinary suffix into one series in arrival order', async () => {
  const old = definition('held.same', false, false, 'float');
  const revised = { ...old, start: { at: { event: 'enter' }, capture: { check: { read: "args['value']['units']", type: 'float' } } } };
  const f = await fixture(old, revised);
  try {
    const latch = Promise.withResolvers<void>();
    const pending = f.held({ units: -1e16 }, () => latch.promise);
    f.serve(1);
    await f.runtime.pollNow();
    await f.held({ units: 1e16 });
    latch.resolve();
    await pending;
    await f.held({ units: 1 });
    await f.runtime.forceFlush();
    expect(f.read().flatMap(batch => batch.metrics)).toMatchObject([{ metric: 'held.same', value: { sum: 1 } }]);
  } finally {
    await f.close();
  }
});

it('joins each matching old point and keeps at most one unmatched exact series', async () => {
  const base = definition('held.dimensions', false, false, 'float');
  const old = { ...base, on: base.on.map(rule => ({
    ...rule, capture: { ...rule.capture, key: { read: "result['key']", type: 'string' } },
    emit: { metrics: rule.emit.metrics.map(metric => ({ ...metric, attributes: { key: { field: 'key' } } })) },
  })) };
  const revised = { ...old, start: { at: { event: 'enter' }, capture: { check: { read: "args['value']['units']", type: 'float' } } } };
  const f = await fixture(old, revised);
  try {
    const oldValues = [{ key: 'matched', units: -1e16 }, { key: 'unmatched', units: 7 },
      { key: 'unmatched', units: 5 }, { key: 'does-not-fit', units: 99 }];
    const gates = oldValues.map(() => Promise.withResolvers<void>());
    const pending = oldValues.map((value, index) => f.held(value, () => gates[index].promise));
    f.serve(1);
    await f.runtime.pollNow();
    await f.held({ key: 'matched', units: 1e16 });
    for (const index of [1, 3, 0, 2]) {
      gates[index].resolve();
      expect(await pending[index]).toBe(oldValues[index]);
    }
    await f.held({ key: 'matched', units: 1 });
    await f.runtime.forceFlush();
    const points = f.read().flatMap(batch => batch.metrics);
    expect(points).toHaveLength(2);
    expect(points).toEqual(expect.arrayContaining([
      expect.objectContaining({ metric: 'held.dimensions', attributes: [{ string: 'matched' }], value: { sum: 1 } }),
      expect.objectContaining({ metric: 'held.dimensions', attributes: [{ string: 'unmatched' }], value: { sum: 12 } }),
    ]));
  } finally {
    await f.close();
  }
});

it('folds a retired BigInt label into the same integer series as a Number label', async () => {
  const base = definition('held.integer-label', false);
  const old = { ...base, on: base.on.map(rule => ({
    ...rule, capture: { ...rule.capture, dimension: { read: "result['dimension']", type: 'int' } },
    emit: { metrics: rule.emit.metrics.map(metric => ({ ...metric, attributes: { dimension: { field: 'dimension' } } })) },
  })) };
  const revised = { ...old, start: { at: { event: 'enter' }, capture: { check: { read: "args['value']['units']", type: 'int' } } } };
  const f = await fixture(old, revised);
  try {
    const gate = Promise.withResolvers<void>();
    const original = { units: 7, dimension: 1n };
    const pending = f.held(original, () => gate.promise);
    f.serve(1);
    await f.runtime.pollNow();
    const current = { units: 3, dimension: 1 };
    await f.held(current);
    gate.resolve();
    expect(await pending).toBe(original);
    await f.runtime.forceFlush();
    expect(f.read().flatMap(batch => batch.metrics)).toMatchObject([
      { metric: 'held.integer-label', attributes: [{ int: '1' }], value: { sum: '10' } },
    ]);
  } finally {
    await f.close();
  }
});

it('keeps 2,000 ordinary exact series and ordinary overflow beside one funded unmatched point', async () => {
  const base = definition('held.cardinality', false);
  const old = { ...base, on: base.on.map(rule => ({
    ...rule, capture: { ...rule.capture, key: { read: "result['key']", type: 'string' } },
    emit: { metrics: rule.emit.metrics.map(metric => ({ ...metric, attributes: { key: { field: 'key' } } })) },
  })) };
  const revised = { ...old, start: { at: { event: 'enter' }, capture: { check: { read: "args['value']['units']", type: 'int' } } } };
  const f = await fixture(old, revised);
  try {
    const latch = Promise.withResolvers<void>();
    const pending = f.held({ key: 'late-only', units: 7 }, () => latch.promise);
    f.serve(1);
    await f.runtime.pollNow();
    for (let i = 0; i < 2000; i++) await f.held({ key: 'normal-' + i, units: 1 });
    latch.resolve();
    await pending;
    await f.held({ key: 'late-only', units: 2 });
    await f.held({ key: 'overflow-only', units: 3 });
    await f.runtime.forceFlush();
    const points = f.read().flatMap(batch => batch.metrics) as { attributes: { string?: string }[]; overflow: boolean; value: unknown }[];
    expect(points).toHaveLength(2002);
    expect(points.filter(point => point.overflow)).toMatchObject([{ value: { sum: '5' } }]);
    expect(points.filter(point => point.attributes[0].string === 'late-only')).toMatchObject([{ value: { sum: '7' } }]);
    expect(new Set(points.filter(point => !point.overflow && point.attributes[0].string !== 'late-only')
      .map(point => point.attributes[0].string)).size).toBe(2000);
  } finally {
    await f.close();
  }
});

it('reuses cumulative history when the original encoding is selected again after a cut', async () => {
  const original = definition('held.balance', false, true);
  const f = await fixture(original, definition('held.other', false));
  try {
    await f.held({ units: 3 });
    await f.runtime.forceFlush();
    const old = f.read().flatMap(batch => batch.metrics).find(point => point.metric === 'held.balance.cumulative')!;
    f.api.batches.length = 0;
    const latch = Promise.withResolvers<void>();
    const pending = f.held({ units: 7 }, () => latch.promise);
    f.serve(1);
    await f.runtime.pollNow();
    await f.runtime.forceFlush();
    expect(f.api.batches).toHaveLength(0);
    f.serve(0, { revision: 3 });
    await f.runtime.pollNow();
    await f.held({ units: 5 });
    latch.resolve();
    await pending;
    await f.held({ units: 1 });
    await f.runtime.forceFlush();
    const points = f.read().flatMap(batch => batch.metrics);
    expect(points).toHaveLength(2);
    expect(points.find(point => point.metric === 'held.balance')).toMatchObject({ value: { sum: '13' } });
    expect(points.find(point => point.metric === 'held.balance.cumulative')).toMatchObject({
      value: { sum: '16' }, start_ns: Reflect.get(old, 'start_ns'),
    });
  } finally {
    await f.close();
  }
});

it.each(['withdrawal and restore', 'stop and restore', 'removal and restore', 'expiry and renewal',
  'a new Observation incarnation', 'an unacknowledged predecessor'] as const)(
  'does not enter the old field reader behind %s',
  async fence => {
    const reached = Promise.withResolvers<void>();
    const ack = Promise.withResolvers<void>();
    let at = Date.now();
    const f = await fixture(definition('held.original', false), definition('held.edited', false), async request => {
      if (fence === 'an unacknowledged predecessor' && request.url.endsWith('/v1/observations/batches')) {
        reached.resolve();
        await ack.promise;
      }
      return nodeHttp(request);
    }, { wall: () => at, monotonic: () => at });
    const member = { units: 7 };
    try {
      await f.held({ units: 3 });
      const flushing = f.runtime.forceFlush();
      if (fence === 'an unacknowledged predecessor') await reached.promise;
      else await flushing;
      const latch = Promise.withResolvers<void>();
      const pending = f.held(member, () => latch.promise);
      const frame = f.core.open(f.core.tokens(false)[0]) as Frame;
      const reader = vi.spyOn(frame.bound[0].ret![0], 'captureMetric');
      f.serve(1);
      await f.runtime.pollNow();
      if (fence === 'withdrawal and restore') {
        f.api.disable();
        await f.runtime.pollNow();
        f.serve(1);
      } else if (fence === 'stop and restore') {
        f.serve(1, { enabled: false, stopSerial: 1 });
        await f.runtime.pollNow();
        f.serve(1, { stopSerial: 1 });
      } else if (fence === 'removal and restore') {
        f.api.serve([], []);
        await f.runtime.pollNow();
        f.serve(1);
      } else if (fence === 'expiry and renewal') {
        at += FRESHNESS_MS + 1;
        await f.held({ units: 200 });
      } else if (fence === 'a new Observation incarnation') f.serve(1, { incarnation: 'inc_2' });
      await f.runtime.pollNow();
      latch.resolve();
      expect(await pending).toBe(member);
      expect(reader).not.toHaveBeenCalled();
      ack.resolve();
      await flushing;
      await f.held({ units: 11 });
      await f.runtime.forceFlush();
      expect(f.read().flatMap(batch => batch.metrics).map(point => point.value)).toEqual([{ sum: '3' }, { sum: '11' }]);
    } finally {
      ack.resolve();
      await f.close();
    }
  }
);

it('does not read the retired result when the old call finishes across a runtime restart', async () => {
  const prior = await fixture(definition('held.original', false), definition('held.edited', false));
  const latch = Promise.withResolvers<void>();
  const value = { units: 7 };
  const pending = prior.held(value, () => latch.promise);
  try {
    const frame = prior.core.open(prior.core.tokens(false)[0]) as Frame;
    const read = vi.spyOn(frame.bound[0].ret![0], 'captureMetric');
    prior.serve(1);
    await prior.runtime.pollNow();
    await prior.close();
    const next = await fixture(definition('held.original', false), definition('held.edited', false));
    try {
      next.serve(1);
      await next.runtime.pollNow();
      latch.resolve();
      expect(await pending).toBe(value);
      expect(read).not.toHaveBeenCalled();
      await next.held({ units: 11 });
      await next.runtime.forceFlush();
      expect(next.read().flatMap(batch => batch.metrics)).toMatchObject([{ metric: 'held.edited', value: { sum: '11' } }]);
    } finally {
      await next.close();
    }
  } finally {
    latch.resolve();
    await prior.close();
  }
});

it('masks and merges paired retired/funded-series metrics across revision cuts, and honors denied delivery credit', async () => {
  const maskedDef = (name: string) => ({
    target,
    start: { at: { event: 'enter' } },
    end: { events: ['return', 'unwind'] },
    on: [{
      at: { event: 'return' },
      capture: {
        units: { read: "result['units']", type: 'int' },
        secret: { read: "result['secret']", type: 'string' },
        safe: { read: "result['safe']", type: 'string' },
      },
      emit: {
        metrics: [
          {
            type: 'counter', name: name + '.partial', unit: '1', value: { field: 'units' },
            attributes: { password: { field: 'secret' }, safe: { field: 'safe' } },
          },
          {
            type: 'counter', name: name + '.all_masked', unit: '1', value: { field: 'units' },
            attributes: { password: { field: 'secret' } },
          },
        ],
      },
    }],
  });

  // 1. Granted delivery credit: retired paired call finishes after revision cut with a different
  // secret (and another with missing secret); series merge with redacted slots and zero secret bytes.
  const granted = await fixture(maskedDef('held.masked'), maskedDef('held.masked.v2'), undefined, undefined, ['password']);
  try {
    await granted.held({ units: 2, secret: 'cut-secret-before', safe: 'route-a' });
    await granted.runtime.forceFlush();
    const latch1 = Promise.withResolvers<void>();
    const latch2 = Promise.withResolvers<void>();
    const pending1 = granted.held({ units: 5, secret: 'cut-secret-late', safe: 'route-a' }, () => latch1.promise);
    const pending2 = granted.held({ units: 3, safe: 'route-a' }, () => latch2.promise);
    granted.serve(1);
    await granted.runtime.pollNow();
    latch1.resolve();
    latch2.resolve();
    await Promise.all([pending1, pending2]);
    await granted.held({ units: 11, secret: 'cut-secret-new', safe: 'route-b' });
    await granted.runtime.forceFlush();

    const points = granted.read().flatMap(batch => batch.metrics);
    const latePartial = points.filter(p => p.metric === 'held.masked.partial');
    expect(latePartial).toEqual(expect.arrayContaining([
      expect.objectContaining({ value: { sum: '2' }, attributes: [{ state: 'redacted' }, { string: 'route-a' }] }),
      expect.objectContaining({ value: { sum: '8' }, attributes: [{ state: 'redacted' }, { string: 'route-a' }] }),
    ]));
    const lateAllMasked = points.filter(p => p.metric === 'held.masked.all_masked');
    expect(lateAllMasked).toEqual(expect.arrayContaining([
      expect.objectContaining({ value: { sum: '2' }, attributes: [{ state: 'redacted' }] }),
      expect.objectContaining({ value: { sum: '8' }, attributes: [{ state: 'redacted' }] }),
    ]));
    const newPartial = points.filter(p => p.metric === 'held.masked.v2.partial');
    expect(newPartial).toMatchObject([{ value: { sum: '11' }, attributes: [{ state: 'redacted' }, { string: 'route-b' }] }]);
    const wire = Buffer.concat(granted.api.batches);
    for (const secret of ['cut-secret-before', 'cut-secret-late', 'cut-secret-new']) {
      expect(wire.includes(Buffer.from(secret))).toBe(false);
    }
  } finally {
    await granted.close();
  }

  // 2. Denied delivery credit (unacknowledged predecessor): late retired measurement is dropped.
  const reached = Promise.withResolvers<void>();
  const ack = Promise.withResolvers<void>();
  const denied = await fixture(maskedDef('held.denied'), maskedDef('held.denied.v2'), async request => {
    if (request.url.endsWith('/v1/observations/batches')) {
      reached.resolve();
      await ack.promise;
    }
    return nodeHttp(request);
  }, undefined, ['password']);
  try {
    await denied.held({ units: 2, secret: 'denied-secret-before', safe: 'route-a' });
    const flushing = denied.runtime.forceFlush();
    await reached.promise;
    const latch = Promise.withResolvers<void>();
    const pending = denied.held({ units: 9, secret: 'denied-secret-late', safe: 'route-a' }, () => latch.promise);
    denied.serve(1);
    await denied.runtime.pollNow();
    latch.resolve();
    await pending;
    ack.resolve();
    await flushing;
    await denied.held({ units: 4, secret: 'denied-secret-new', safe: 'route-b' });
    await denied.runtime.forceFlush();

    const points = denied.read().flatMap(batch => batch.metrics);
    expect(points.filter(p => p.metric === 'held.denied.partial').map(p => p.value)).toEqual([{ sum: '2' }]);
    expect(points.filter(p => p.metric === 'held.denied.v2.partial')).toMatchObject([
      { value: { sum: '4' }, attributes: [{ state: 'redacted' }, { string: 'route-b' }] },
    ]);
    const wire = Buffer.concat(denied.api.batches);
    for (const secret of ['denied-secret-before', 'denied-secret-late', 'denied-secret-new']) {
      expect(wire.includes(Buffer.from(secret))).toBe(false);
    }
  } finally {
    ack.resolve();
    await denied.close();
  }
});
