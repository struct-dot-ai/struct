import { afterAll, expect, it } from 'vitest';
import { Core, now } from '../../src/observations/runtime/core/core.js';
import { cleanupHarness, compile, configPackage, decodeAll, type DefinitionRecord } from './runtime-harness.js';

afterAll(cleanupHarness);

const target = { module: 'registry/work.mjs', symbol: 'visit' };
const emit = (name: string, type = 'counter', unit = '1') => ({ type, name, unit, value: { field: 'v' }, attributes: {} });
const metric = (observation: string, metrics: ReturnType<typeof emit>[], event?: string, valueType = 'int') => ({
  observation,
  definition: { target, at: { event: 'return' }, capture: { v: { read: 'result', type: valueType } },
    emit: { metrics, ...(event ? { event: { name: event, attributes: {} } } : {}) } },
});

function fixture(records: DefinitionRecord[]) {
  const core = new Core(() => null);
  expect(core.configure({ resource: [], batch_records: 512 })).toBeNull();
  const mod = core.registerModule(target.module, { sites: [{ symbol: target.symbol, params: [], async: true, kind: 'function' }] });
  const entries = new Map(records.map(r => [r.observation, r.record.artifact.definition_id]));
  const pkg = (keys: string[]) => {
    const { payload, ...size } = configPackage(records, keys.map(id => ({ id, definitions: [entries.get(id)!] })));
    return { payload, descriptor: Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'r' }, ...size })) };
  };
  const install = (...ids: string[]) => { const { descriptor, payload } = pkg(ids); expect(core.init(descriptor, payload)).toBeNull(); };
  const start = () => core.enter(core.bind(mod, 1)[0], undefined, [], now());
  const end = (token: number, amount: number) => core.exit(token, 0, amount, now());
  const drain = () => {
    const events: string[] = [], points: { metric: string; value: { sum?: string; gauge?: string }; start_ns: string; time_ns: string; encoding_id: string }[] = [];
    for (let raw = core.drain(); raw !== null; raw = core.drain()) {
      const batch = decodeAll(raw, records);
      points.push(...batch.metrics as typeof points);
      events.push(...batch.events.map(e => e.event));
    }
    return { points, events };
  };
  return { core, pkg, install, start, end, call: (value: number) => end(start(), value), drain, cut: () => { core.tick(true); return drain(); } };
}

it('reserves 1,000 encodings in order and retries a refused sibling once the retired table collects', () => {
  const groups = Array.from({ length: 125 }, (_, i) => metric('g' + i, Array.from({ length: 8 }, (_, j) => emit('calls.' + (8 * i + j)))));
  const denied = metric('last', [emit('calls.1000')], 'still.bound');
  const firstSeven = metric('seven', Array.from({ length: 7 }, (_, i) => emit('calls.' + i)));
  const f = fixture(compile([...groups, denied, firstSeven]));
  const ids = groups.map(x => x.observation);
  f.install(...ids, 'last');
  f.call(1);
  f.core.tick(true);
  expect(f.core.health().refused.metric_unregistered).toBe(2);
  f.install('last', 'seven', ...ids.slice(1));
  f.core.tick(true);
  const first = f.drain();
  expect(first.points.map(p => p.metric)).toEqual(Array.from({ length: 1000 }, (_, i) => 'calls.' + i));
  expect(first.points.every(p => p.value.sum === '1')).toBe(true);
  expect(first.events).toEqual(['still.bound']);
  f.call(2);
  const finishing = f.cut();
  expect(finishing.points).toHaveLength(999);
  expect(finishing.points.every(p => p.metric !== 'calls.7' && p.metric !== 'calls.1000' && p.value.sum === '2')).toBe(true);
  const settled = f.core.health().refused.metric_unregistered;
  f.call(3);
  const after = f.cut();
  expect(after.events).toEqual(['still.bound']);
  expect(after.points.map(p => p.metric)).toEqual([...Array.from({ length: 1000 }, (_, i) => 'calls.' + i).filter(n => n !== 'calls.7'), 'calls.1000']);
  expect(after.points.every(p => p.value.sum === '3')).toBe(true);
  expect(f.core.health().refused.metric_unregistered).toBe(settled);
});

it('keeps shared cumulative owners and admits same-name replacement outputs independently', () => {
  const f = fixture(compile([
    metric('a', [emit('jobs.busy', 'up_down_counter')]), metric('b', [emit('jobs.busy', 'up_down_counter')]),
    metric('wrong', [emit('jobs.busy', 'gauge'), emit('healthy')], 'with.conflict'),
    metric('unit', [emit('jobs.busy', 'up_down_counter', 'ms')]),
  ]));
  f.install('a', 'b', 'wrong', 'unit');
  f.call(3);
  const first = f.cut();
  const old = first.points.find(p => p.metric === 'jobs.busy')!;
  expect(old.value.sum).toBe('6');
  expect(first.points.map(p => p.metric)).toEqual(['jobs.busy', 'healthy']);
  expect(first.events).toEqual(['with.conflict']);
  f.install('unit', 'wrong', 'b');
  f.call(2);
  const survivor = f.cut().points.find(p => p.metric === 'jobs.busy')!;
  expect(survivor).toMatchObject({ value: { sum: '8' }, start_ns: old.start_ns });
  expect(f.cut().points).toMatchObject([{ metric: 'jobs.busy', value: { sum: '8' }, start_ns: old.start_ns }]);
  f.call(4);
  f.install('wrong', 'unit');
  f.call(11);
  const replaced = f.cut();
  expect(replaced.events).toEqual(['with.conflict', 'with.conflict']);
  expect(replaced.points.map(p => [p.metric, p.value])).toEqual([['jobs.busy', { sum: '12' }], ['healthy', { sum: '15' }], ['jobs.busy', { gauge: '11' }]]);
  expect(replaced.points[0].start_ns).toBe(old.start_ns);
  expect(f.cut().points).toMatchObject([{ metric: 'jobs.busy', value: { gauge: '11' } }]);
  f.install('unit');
  f.call(5);
  const fresh = f.cut().points;
  expect(fresh).toMatchObject([{ metric: 'jobs.busy', value: { sum: '5' } }]);
  expect(fresh[0].encoding_id).not.toBe(old.encoding_id);
  f.install();
  expect(f.cut().points).toEqual([]);
});

it('keeps a quick same-encoding add-back in its interval and cannot publish through a stop', async () => {
  const f = fixture(compile([metric('old', [emit('balance', 'up_down_counter')]), metric('other', [emit('unpublished')])]));
  f.install('old');
  f.call(3);
  const first = f.cut().points[0];
  const pkg = f.pkg(['other']);
  const plan = await f.core.preparePackage(pkg.descriptor, pkg.payload, () => true);
  if (typeof plan === 'string') throw Error(plan);
  f.call(5);
  const held = f.start();
  f.install();
  expect(f.core.publishPrepared(plan)).toBe(false);
  f.install('old');
  f.end(held, 100);
  f.call(7);
  expect(f.cut().points).toMatchObject([{ metric: 'balance', value: { sum: '15' }, start_ns: first.start_ns }]);
  f.call(11);
  f.install();
  expect(f.cut().points).toMatchObject([{ metric: 'balance', value: { sum: '26' }, start_ns: first.start_ns }]);
  expect(f.cut().points).toEqual([]);
  f.install('old');
  f.call(2);
  const fresh = f.cut().points;
  expect(fresh).toMatchObject([{ metric: 'balance', value: { sum: '2' } }]);
  expect(BigInt(fresh[0].start_ns)).toBeGreaterThan(BigInt(first.start_ns));
});

it('keeps the cumulative start when int and float registrations share one encoding', () => {
  const first = metric('int', [emit('shared.qty', 'up_down_counter')]);
  const second = metric('float', [emit('shared.qty', 'up_down_counter')], undefined, 'float');
  const f = fixture(compile([first, second]));
  f.install('int');
  f.call(2);
  const initial = f.cut().points[0];
  f.install('int', 'float');
  f.call(4);
  const shared = f.cut().points;
  expect(shared).toHaveLength(1);
  expect(shared[0]).toMatchObject({ encoding_id: initial.encoding_id, start_ns: initial.start_ns });
  expect(Number(shared[0].value.sum)).toBe(10);
  f.install('int');
  f.call(1);
  expect(Number(f.cut().points[0].value.sum)).toBe(11);
});
